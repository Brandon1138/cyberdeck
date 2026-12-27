"""Small deterministic checks for the service runner. Never launches a broker."""
from hashlib import sha256
from io import BytesIO
from itertools import islice
from pathlib import Path
from runpy import run_path
import json
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True
from coordination_service_fixture import check_checkpoint, encode, history

summarize = run_path(str(Path(__file__).with_name("bench-coordination-service.py")))["summarize"]


class ServiceMatrix(unittest.TestCase):
    def test_misses_and_holds_stay_in_denominator(self):
        rows = [dict(outcome="ok", healthyMs=i, observedStartupMs=i, peakKiB=100,
                     writeMs=[2], readMs=[1, 1], cpuMs=5, mixedMs=10) for i in range(1, 20)]
        rows.append(dict(outcome="timeout", observedStartupMs=100))
        stats = summarize(rows, 18)
        self.assertEqual(stats["attempts"], 20)
        self.assertEqual(stats["verified"], 19)
        self.assertEqual(stats["deadlineMisses"], 2)
        self.assertEqual(stats["healthyMs"]["p95"], 19)
        self.assertIsNone(stats["healthyMs"]["p100"])
        self.assertEqual(stats["worstObservedMs"], 100)
        rows[0] = dict(outcome="hold", observedStartupMs=5)
        stats = summarize(rows, 18)
        self.assertEqual(stats["deadlineMisses"], 3)
        self.assertIsNone(stats["healthyMs"]["p95"])
        self.assertEqual(stats["outcomes"]["hold"], 1)
        self.assertEqual(stats["outcomes"]["timeout"], 1)

    def test_checkpoint_keeps_order_and_rejects_dropped_receipts(self):
        # Model three full cycles without requiring a 64 MiB broker checkpoint.
        targets = 4
        rows = list(islice(history(targets, dense=True), targets + 3 * 127))
        data = b"".join(rows)
        spec = dict(count=len(rows), bytes=len(data), sha256=sha256(data).hexdigest())
        with tempfile.TemporaryDirectory() as tmp:
            archive = Path(tmp) / "source"
            archive.write_bytes(data)
            for i in range(targets + 127, targets + 254):
                rows[i] = encode(dict(json.loads(rows[i]), subjects=[]))
            check_checkpoint(BytesIO(b"".join(rows)), archive, spec, targets)
            rows[targets + 127] = encode(dict(json.loads(rows[targets + 127]), receipts=[]))
            with self.assertRaisesRegex(RuntimeError, "Checkpoint row"):
                check_checkpoint(BytesIO(b"".join(rows)), archive, spec, targets)


if __name__ == "__main__":
    unittest.main()
