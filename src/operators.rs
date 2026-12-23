//! The single authoritative registry of built-in mutation operators.
//!
//! CLI validation, shell completion, the `operators` command, SARIF rule
//! descriptions, corpus validation, and the filter parsers all read this table.
//! Add or describe an operator here and nowhere else.

/// All built-in mutation operators, sorted by ID.
///
/// Each entry is `(id, one-line description)`. The slice is kept in ascending
/// lexicographic order so that `cargo soro-mutants operators` always emits a
/// deterministic list without any runtime sorting.
pub const BUILTIN_OPERATORS: &[(&str, &str)] = &[
    ("AUTH-001", "remove a require_auth() call"),
    (
        "AUTH-002",
        "replace require_auth() receiver with a different Address parameter",
    ),
    (
        "AUTH-003",
        "replace require_auth_for_args(...) argument set with an empty Soroban Vec",
    ),
    (
        "AUTH-004",
        "skip or redirect authorization through a simple local require_auth() helper",
    ),
    (
        "AUTH-005",
        "replace a stored admin/owner authority Address with another Address parameter",
    ),
    (
        "AUTH-006",
        "remove or redirect authorization in a recognized Soroban initialization entrypoint",
    ),
    (
        "AUTH-007",
        "remove or redirect authorization in a recognized Soroban contract upgrade entrypoint",
    ),
    ("CALL-001", "replace direct Env::invoke_contract dependency address with another typed Address parameter"),
    ("CALL-002", "replace a generated contract-client call argument with another compatible typed parameter"),
    ("CALL-003", "remove a supported generated contract-client return mismatch check"),
    (
        "EVENT-001",
        "remove a Soroban event publication (env.events().publish(...))",
    ),
    (
        "EVENT-002",
        "remove a standalone #[contractevent] typed event publication",
    ),
    (
        "EVENT-003",
        "replace an Address field in a typed Soroban event with another Address parameter",
    ),
    (
        "EVENT-004",
        "replace a numeric field in a typed Soroban event with zero",
    ),
    (
        "EVENT-005",
        "replace a typed Soroban event topic Address with another Address parameter",
    ),
    (
        "EVENT-006",
        "replace a typed Soroban event topic symbol literal with another valid symbol",
    ),
    (
        "EVENT-007",
        "invert a boolean field in a typed Soroban event at publication",
    ),
    (
        "STORAGE-001",
        "replace a direct Soroban storage class accessor with another storage class",
    ),
    (
        "TOKEN-001",
        "swap the sender and recipient arguments of a token transfer",
    ),
    (
        "TOKEN-002",
        "swap the owner and spender Address arguments of a token allowance call",
    ),
    (
        "TOKEN-003",
        "replace a typed token transfer amount with zero or one",
    ),
    (
        "TOKEN-004",
        "replace a recognized token client receiver with another in-scope token client",
    ),
    (
        "TOKEN-005",
        "remove a standalone typed token-client approve statement",
    ),
    (
        "TOKEN-006",
        "replace a typed token approve expiration ledger with zero",
    ),
    (
        "TTL-001",
        "remove an extend_ttl() call on a Soroban storage accessor",
    ),
    (
        "TTL-002",
        "renew storage TTL even when remaining lifetime exceeds threshold",
    ),
    (
        "TTL-003",
        "shorten storage TTL extension target to its threshold",
    ),
];

const fn collect_ids() -> [&'static str; BUILTIN_OPERATORS.len()] {
    let mut ids = [""; BUILTIN_OPERATORS.len()];
    let mut index = 0;
    while index < ids.len() {
        ids[index] = BUILTIN_OPERATORS[index].0;
        index += 1;
    }
    ids
}

/// Built-in operator IDs, derived from [`BUILTIN_OPERATORS`] at compile time.
pub const BUILTIN_OPERATOR_IDS: &[&str] = &collect_ids();

/// Returns whether `id` names a built-in operator. Matching is case-sensitive.
pub fn is_builtin(id: &str) -> bool {
    BUILTIN_OPERATOR_IDS.contains(&id)
}

/// Returns the one-line description of a built-in operator.
pub fn description(id: &str) -> Option<&'static str> {
    BUILTIN_OPERATORS
        .iter()
        .find(|(candidate, _)| *candidate == id)
        .map(|(_, description)| *description)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_ids_match_the_registry_and_are_strictly_sorted() {
        let ids: Vec<&str> = BUILTIN_OPERATORS.iter().map(|(id, _)| *id).collect();
        assert_eq!(BUILTIN_OPERATOR_IDS, ids);
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn lookups_accept_registered_ids_only() {
        assert!(is_builtin("AUTH-001"));
        assert_eq!(
            description("AUTH-001"),
            Some("remove a require_auth() call")
        );
        for unknown in ["", "auth-001", "AUTH-999"] {
            assert!(!is_builtin(unknown));
            assert_eq!(description(unknown), None);
        }
    }
}
