"""No real identities, sockets or system services required."""
import unittest
from owner import allowed, READS


class TestOwner(unittest.TestCase):
    def setUp(self):
        binding = dict(serviceId="test", deviceId="device", principalId="link-station",
                       principalRevision=1, deviceRevision=1, entry="sshReadOnly",
                       fingerprint="a" * 64, instance="example", mapping="b" * 64,
                       actions=READS, maxSeconds=300, hostKeySha256="c" * 64)
        self.policy = {"from": 1000, "until": 2000, "binding": binding}
        self.proposal = dict(binding, requestId="req-" + "1" * 32, requestedAt=1100,
                             reviewUntil=1160, expiresAt=1400)

    def test_exact_binding(self):
        self.assertTrue(allowed(self.proposal, self.policy, 1101))
        for field in self.proposal:
            with self.subTest(field=field):
                altered = dict(self.proposal, **{field: "different"})
                self.assertFalse(allowed(altered, self.policy, 1101))
                altered.pop(field)
                self.assertFalse(allowed(altered, self.policy, 1101))
        self.assertFalse(allowed(dict(self.proposal, extra=True), self.policy, 1101))

    def test_time_boundaries(self):
        for t in (999, 1099, 1160, 2000):
            self.assertFalse(allowed(self.proposal, self.policy, t))
        self.assertFalse(allowed(self.proposal, dict(self.policy, until=1399), 1101))

    def test_cannot_raise_ceiling_by_configuration(self):
        for change in ({"actions": "update"}, {"maxSeconds": 301}, {"entry": "management"}):
            policy = dict(self.policy, binding=dict(self.policy["binding"], **change))
            self.assertFalse(allowed(dict(self.proposal, **change), policy, 1101))


if __name__ == "__main__":
    unittest.main()
