"""Standalone reservation readers must enforce the same limit before parsing."""

import hashlib
import io
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock

import codex_reset_guard as guard
import codex_reset_manager as manager
import install_linux as installer
from tests.test_manager import FakeServices, NOW, credit, write_manifest


LIMIT = 256 * 1024


class ManifestLimitTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.target = credit("test", NOW + 5000)
        self.path = write_manifest(self.root, self.target, schema=2)
        self.layout = SimpleNamespace(manifests=self.path.parent)

    def test_exact_byte_limit_preserves_python_schemas(self) -> None:
        for schema in (1, 2, 3):
            with self.subTest(schema=schema):
                path = write_manifest(self.root, self.target, schema=schema)
                value = json.loads(path.read_bytes())
                # Stress both path fields with 32,767 three-byte characters each.
                value["runtime"]["codexHome"] = "가" * 32_767
                value["runtime"]["codexExe"] = "나" * 32_767
                data = json.dumps(value, ensure_ascii=False, indent=2).encode().ljust(LIMIT)
                self.assertEqual(len(data), LIMIT)
                path.write_bytes(data)
                loaded = guard._load_json(path)
                guard._validate_manifest(loaded)
                self.assertEqual(loaded, value)
                self.assertEqual(manager._read_job(path).schema_version, schema)
                self.assertEqual(installer._manifest_inventory(self.layout), [(path.resolve(), value)])
                self.assertEqual(installer._reservation_sha256(path), hashlib.sha256(data).hexdigest())

    def test_native_schema_is_readable_but_never_adopted_as_a_python_job(self) -> None:
        value = json.loads(self.path.read_bytes())
        value["schemaVersion"] = 4
        value["nativeSha256"] = "d" * 64
        value["runtime"]["contract"] = "exact-credit-v1"
        value["task"]["name"] = (
            rf"\CodexResetCredit\Consume-{self.target['creditIdSha256'][:12]}-{value['jobId'][:8]}"
        )
        value["schedule"]["triggerAtUtc"] = guard._iso_utc(self.target["expiresAt"] - 525)
        self.path.write_bytes(json.dumps(value).encode().ljust(LIMIT))
        self.assertEqual(installer._manifest_inventory(self.layout)[0][1], value)
        self.assertEqual(guard._load_json(self.path), value)
        with self.assertRaisesRegex(guard.GuardError, "schema version"):
            guard._validate_manifest(value)
        with self.assertRaises(manager.ManagerError) as error:
            manager._read_job(self.path)
        self.assertEqual(error.exception.code, "MANIFEST_INVALID")

    def test_one_bounded_read_even_if_open_file_is_larger_than_path(self) -> None:
        value = json.loads(self.path.read_bytes())
        value["runtime"]["codexHome"] = "/mock/가"
        data = json.dumps(value, ensure_ascii=False).encode().ljust(LIMIT + 1)
        self.assertLess(len(data.decode()), LIMIT)
        # The path still points to a small, valid job. Only the opened handle
        # reveals the extra byte. The valid prefix must never reach the parser.
        for read, error in (
            (lambda: guard._load_json(self.path), guard.GuardError),
            (lambda: manager._read_job(self.path), manager.ManagerError),
            (lambda: installer._manifest_inventory(self.layout), installer.InstallError),
            (lambda: installer._reservation_sha256(self.path), installer.InstallError),
        ):
            with self.subTest(reader=error.__name__):
                stream = io.BytesIO(data)
                with (
                    mock.patch.object(Path, "open", return_value=stream) as opened,
                    mock.patch.object(stream, "read", wraps=stream.read) as consumed,
                    mock.patch.object(json, "loads") as parse,
                ):
                    with self.assertRaises(error):
                        read()
                    opened.assert_called_once_with("rb")
                    consumed.assert_called_once_with(LIMIT + 1)
                    parse.assert_not_called()
                    self.assertTrue(stream.closed)

    def test_oversize_replacement_blocks_waiting_guard_and_inventory(self) -> None:
        window = guard._LinuxLiveWindow(self.path, mock.Mock(), lambda: NOW)
        oversized = self.path.read_bytes().ljust(1024 * 1024)
        self.path.write_bytes(oversized)
        with self.assertRaises(guard.GuardError):
            window.read_reservation()
        with self.assertRaises(installer.InstallError):
            installer._manifest_inventory(self.layout)
        services = FakeServices(self.root, [self.target])
        controller = manager.Controller(self.root, services=services, now=lambda: NOW)
        status = controller.enable()
        self.assertEqual(status["blockedCode"], "MANIFEST_INVALID")
        self.assertEqual(services.created, 0)
        self.assertEqual(self.path.read_bytes(), oversized)

    def test_invalid_data_surfaces_as_reader_errors(self) -> None:
        for data in (b'{"state":', b'{"state":"\xff"}', b"[" * 10000, b"null"):
            with self.subTest(prefix=data[:10]):
                self.path.write_bytes(data)
                with self.assertRaises(guard.GuardError):
                    guard._load_json(self.path)
                with self.assertRaises(manager.ManagerError) as error:
                    manager._read_job(self.path)
                self.assertEqual(error.exception.code, "MANIFEST_INVALID")
                with self.assertRaises(installer.InstallError):
                    installer._manifest_inventory(self.layout)

    def test_read_failures_block_all_three_readers(self) -> None:
        with mock.patch.object(Path, "open", side_effect=OSError("unable to open")):
            with self.assertRaises(guard.GuardError):
                guard._load_json(self.path)
            with self.assertRaises(manager.ManagerError) as error:
                manager._read_job(self.path)
            self.assertEqual(error.exception.code, "MANIFEST_INVALID")
            with self.assertRaises(installer.InstallError):
                installer._manifest_inventory(self.layout)

    def test_other_json_is_not_subject_to_the_reservation_limit(self) -> None:
        path = self.root / "policy.json"
        path.write_bytes(b"{}".ljust(LIMIT + 1))
        self.assertEqual(guard._load_json(path, manifest=False), {})
        self.assertEqual(manager._read_object(path, "POLICY_INVALID"), {})
        self.assertEqual(installer._read_json(path, "Manager policy"), {})
