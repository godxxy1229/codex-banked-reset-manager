"""Offline CLI verification diagnostics. No npm, Codex, accounts or network."""

from __future__ import annotations

import json
import subprocess
import unittest
from pathlib import Path
from unittest import mock

import codex_reset_guard as guard
import install_linux as installer
from tests import test_guard_v2
from tests.test_linux_guard import VERSION, audit_payload


class CreditDetailCompatibilityTests(unittest.TestCase):
    def setUp(self):
        self.schema = test_guard_v2.ConsumeSchemaTests()
        self.schema.setUp()
        self.defs = self.schema.rates["definitions"]
        self.detail = self.defs["RateLimitResetCredit"]
        self.fields = self.detail["properties"]
        self.fields["source"] = {"type": "string"}
        self.fields["status"] = {"type": "string", "enum": ["available", "expired"]}
        self.fields["resetType"] = {"$ref": "#/definitions/ResetType"}
        self.defs["ResetType"] = {"type": ["string", "null"], "enum": ["codexRateLimits", "future"]}

    def test_optional_extension_and_retained_literals_allow_zero_and_one(self):
        self.detail["required"] = ["id", "status", "resetType"]
        self.schema.check()
        empty = {"rateLimitResetCredits": {"availableCount": 0, "credits": []}}
        self.assertEqual(guard._safe_compatibility_rows(empty), [])
        single = test_guard_v2.rate_response()
        self.assertEqual(len(guard._safe_compatibility_rows(single)), 1)
        single["rateLimitResetCredits"]["credits"][0]["source"] = "future"
        with self.assertRaises(guard.GuardError):
            guard._safe_compatibility_rows(single)

    def test_incompatible_generated_detail_fails_before_initialization_even_on_exit_zero(self):
        def generate(command, **kwargs):
            output = Path(command[-1]) / "v2"
            output.mkdir()
            for name, schema in (
                ("ConsumeAccountRateLimitResetCreditParams", self.schema.params),
                ("ConsumeAccountRateLimitResetCreditResponse", self.schema.response),
                ("GetAccountRateLimitsResponse", self.schema.rates),
            ):
                (output / f"{name}.json").write_text(json.dumps(schema), encoding="utf-8")
            return subprocess.CompletedProcess(command, 0)

        binary = test_guard_v2.CompatibilityTests().binary()
        for obj, change in (
            (self.detail, {"required": ["id", "source"]}),
            (self.fields, {"status": {"enum": ["active"]}}),
            (self.defs, {"ResetType": {"enum": ["usage"]}}),
            (self.defs, {"ResetType": {"enum": "codexRateLimits"}}),
            (self.fields, {"status": {"$ref": "#/definitions/Missing"}}),
        ):
            with (
                self.subTest(change=change), mock.patch.dict(obj, change),
                mock.patch.object(guard, "_find_native_codex", return_value=Path(binary.path)),
                mock.patch.object(guard, "_npm_package_version_for_native", return_value="0.144.1"),
                mock.patch.object(guard, "_binary_info", return_value=binary),
                mock.patch.object(guard.subprocess, "run", side_effect=generate) as generated,
                mock.patch.object(guard, "AppServerTransport") as server,
                self.assertRaises(guard.GuardError),
            ):
                guard.validate_cli_compatibility(codex_home=Path("."))
            generated.assert_called_once()
            server.assert_not_called()


class LinuxCliCompatibilityTests(unittest.TestCase):
    def admission_error(self, install, audit, expected: str, *, native: bool = True) -> None:
        exe = Path("fake/codex").resolve()
        pin = {"path": str(exe), "packageVersion": VERSION}
        def command(args, **kwargs):
            if args[1] == "install" and native:
                path = kwargs["cwd"] / "node_modules/@openai/codex-linux-x64/vendor/x86_64-unknown-linux-musl/bin/codex"
                path.parent.mkdir(parents=True)
                path.touch()
            outcome = install if args[1] == "install" else audit
            if isinstance(outcome, Exception):
                raise outcome
            return outcome

        with (
            mock.patch.object(installer, "_load_module", return_value=guard),
            mock.patch.object(guard, "_is_linux", return_value=True),
            mock.patch.object(guard, "observe_cli_pin", return_value=pin),
            mock.patch.object(guard, "_linux_native_package_root", return_value=(exe.parent, "x64")),
            mock.patch.object(guard, "_validated_npm_launcher", return_value=exe.parent / "npm"),
            mock.patch.object(guard.subprocess, "run", side_effect=command) as runner,
            self.assertRaises(installer.InstallError) as caught,
        ):
            installer._validate_full_cli_trust(Path("fake/guard.py"), exe)
        self.assertIn(expected, str(caught.exception))
        self.assertNotIn("LOCAL_DETAIL", str(caught.exception))
        self.assertNotIn(str(exe.parent), str(caught.exception))
        self.assertEqual(runner.call_count, 2 if install == self.success and native else 1)

    success = subprocess.CompletedProcess([], 0, "", "")
    failed = subprocess.CompletedProcess([], 1, "LOCAL_DETAIL", "LOCAL_DETAIL")

    def test_install_and_audit_failures_have_distinct_actions(self):
        for failure in [self.failed, OSError("LOCAL_DETAIL"), subprocess.TimeoutExpired("LOCAL_DETAIL", 1)]:
            with self.subTest(error=type(failure).__name__):
                self.admission_error(failure, None, "verification copy")
                self.admission_error(self.success, failure, "npm audit signatures")

    def test_optional_package_can_be_missing_even_after_a_successful_install(self):
        self.admission_error(self.success, None, "free space", native=False)

    def test_successful_audit_without_required_evidence_is_not_accepted(self):
        missing = audit_payload()
        del missing["verified"][0]["attestationBundles"]
        for output in [
            "LOCAL_DETAIL", "[]", '{"invalid":[],"missing":[]}', json.dumps(missing),
        ]:
            with self.subTest(length=len(output)):
                self.admission_error(
                    self.success, subprocess.CompletedProcess([], 0, output, ""), "npm 11.12.0"
                )

    def test_failed_provenance_is_not_reported_as_an_old_npm(self):
        invalid = audit_payload()
        invalid["invalid"] = ["LOCAL_DETAIL"]
        self.admission_error(self.success, subprocess.CompletedProcess([], 0, json.dumps(invalid), ""),
                             "provenance validation failed")

    def test_previous_guards_use_an_actionable_fallback(self):
        old = mock.Mock(spec=["validate_linux_cli_trust"])
        old.validate_linux_cli_trust.side_effect = RuntimeError("LOCAL_DETAIL")
        with (
            mock.patch.object(installer, "_load_module", return_value=old),
            self.assertRaisesRegex(installer.InstallError, r"^Codex npm provenance validation failed\.$"),
        ):
            installer._validate_full_cli_trust(Path("old.py"), Path("fake"))
