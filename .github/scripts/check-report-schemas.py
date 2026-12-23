#!/usr/bin/env python3
"""Validate generated version-one reports and forward-compatible additions."""
import json
import subprocess
import tempfile
from pathlib import Path

import jsonschema

ROOT = Path(__file__).resolve().parents[2]
BINARY = ROOT / "target" / "debug" / "cargo-soro-mutants"


def generate(*args):
    result = subprocess.run([str(BINARY), *map(str, args)], check=True, text=True, capture_output=True)
    return json.loads(result.stdout)


with tempfile.TemporaryDirectory(prefix="soro-report-schema-") as temp:
    root = Path(temp)
    (root / "src").mkdir()
    (root / "Cargo.toml").write_text('[package]\nname="schema-fixture"\nversion="0.1.0"\nedition="2021"\n[workspace]\n')
    (root / "src" / "lib.rs").write_text('fn live(user: soroban_sdk::Address) { user.require_auth(); }\n')
    (root / "src" / "lib.rs").write_text('fn live(user: soroban_sdk::Address) { user.require_auth(); }\nfn second(user: soroban_sdk::Address) { user.require_auth(); }\n')
    counted = generate("list", root, "--json", "--function", "live")
    counts = counted["discovery_counts"]
    assert counts == {"candidates": 2, "filtered_out": 1, "directive_suppressed": 0, "equivalent_suppressed": 0, "selected": 1}, counts
    empty_test = generate("test", root, "--json", "--file", "missing.rs")
    counts = empty_test["metadata"]["discovery_counts"]
    assert counts["candidates"] == 2 and counts["filtered_out"] == 2 and counts["selected"] == 0, counts
    reports = {
        "operators": generate("operators", "--json"),
        "list": generate("list", root, "--json", "--operator", "AUTH-001"),
        "test": generate("test", root, "--json", "--file", "missing.rs"),
    }
    for name, report in reports.items():
        schema = json.loads((ROOT / "schemas" / "v1" / f"{name}.schema.json").read_text())
        jsonschema.Draft202012Validator.check_schema(schema)
        validator = jsonschema.Draft202012Validator(schema)
        validator.validate(report)
        validator.validate({**report, "future_field": {"allowed": True}})
        invalid = {**report, "schema_version": 2}
        if validator.is_valid(invalid):
            raise AssertionError(f"{name} schema accepted the wrong version")
        print(f"validated {name} report")

    sarif_schema = json.loads((ROOT / "schemas" / "v1" / "sarif-schema-2.1.0.json").read_text())
    sarif_validator = jsonschema.Draft4Validator(sarif_schema)
    empty_sarif = generate("test", root, "--sarif", "--file", "missing.rs")
    sarif_validator.validate(empty_sarif)
    example_sarif = json.loads((ROOT / "docs" / "sarif-report-example.json").read_text())
    sarif_validator.validate(example_sarif)
    print("validated empty generated SARIF and documented example against OASIS SARIF 2.1.0")
    multi = root / "multi fixture"
    (multi / "src").mkdir(parents=True)
    (multi / "Cargo.toml").write_text('[package]\nname="sarif-multi"\nversion="0.1.0"\nedition="2021"\n[workspace]\n')
    (multi / "src" / "lib.rs").write_text('pub struct Address; impl Address { pub fn require_auth(&self) {} }\n#[path="space name.rs"] mod nested;\npub fn a(x: Address) { x.require_auth(); }\n')
    (multi / "src" / "space name.rs").write_text('pub fn b(x: crate::Address) { x.require_auth(); }\n')
    multi_sarif = generate("test", multi, "--sarif", "--no-progress")
    sarif_validator.validate(multi_sarif)
    findings = multi_sarif["runs"][0]["results"]
    assert len(findings) >= 2, findings
    for finding in findings:
        region = finding["locations"][0]["physicalLocation"]["region"]
        assert region["startLine"] > 0 and region["startColumn"] > 0
    uris = [f["locations"][0]["physicalLocation"]["artifactLocation"]["uri"] for f in findings]
    assert "src/space%20name.rs" in uris, uris
    print("validated generated multi-result SARIF")

