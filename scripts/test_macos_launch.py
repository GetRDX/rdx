import unittest

from verify_macos_launch import VerificationError, job_fields, validate_doctor

VALID_REMOTE_SESSIONS = ("not_implemented", "not_attempted")
INVALID_REMOTE_SESSIONS = ("ready", "available")


class LaunchStateTests(unittest.TestCase):
    def test_completed_job_is_not_its_active_coalition(self):
        output = (
            "gui/501/dev.example.verify = {\n"
            "\tstate = not running\n"
            "\truns = 1\n"
            "\tlast exit code = 0\n"
            "\tresource coalition = {\n"
            "\t\tstate = active\n"
            "\t}\n"
            "}\n"
        )
        self.assertEqual(job_fields(output), {
            "state": "not running", "runs": "1", "last exit code": "0",
        })

    def test_nested_fields_cannot_supply_missing_job_state(self):
        output = (
            "gui/501/dev.example.verify = {\n"
            "\tresource coalition = {\n"
            "\t\tpath = /tmp/example.plist\n"
            "\t\tprogram = /usr/bin/true\n"
            "\t\tstate = not running\n"
            "\t\truns = 1\n"
            "\t\tlast exit code = 0\n"
            "\t}\n"
            "}\n"
        )
        self.assertEqual(job_fields(output), {})

    def test_job_ownership_uses_top_level_configuration(self):
        output = (
            "gui/501/dev.example.verify = {\n"
            "\tpath = /tmp/owned.plist\n"
            "\tprogram = /usr/bin/true\n"
            "\tresource coalition = {\n"
            "\t\tpath = /tmp/other.plist\n"
            "\t\tprogram = /usr/bin/false\n"
            "\t}\n"
            "}\n"
        )
        self.assertEqual(job_fields(output), {
            "path": "/tmp/owned.plist", "program": "/usr/bin/true",
        })


class DoctorScopeTests(unittest.TestCase):
    def doctor(self, remote_sessions):
        return {
            "schema_version": 1,
            "platform": "macos",
            "attribution": "bundle_identity_recognized_attribution_unverified",
            "capture_operation": "not_attempted",
            "input_operation": "not_attempted",
            "remote_sessions": remote_sessions,
            "screen_capture": "granted",
            "accessibility": "not_granted",
        }

    def test_accepts_allowed_remote_sessions(self):
        for remote_sessions in VALID_REMOTE_SESSIONS:
            with self.subTest(remote_sessions=remote_sessions):
                validate_doctor(self.doctor(remote_sessions))

    def test_rejects_non_setup_remote_sessions(self):
        for remote_sessions in INVALID_REMOTE_SESSIONS:
            with self.subTest(remote_sessions=remote_sessions):
                with self.assertRaisesRegex(VerificationError, "doctor_scope_invalid"):
                    validate_doctor(self.doctor(remote_sessions))


if __name__ == "__main__":
    unittest.main()
