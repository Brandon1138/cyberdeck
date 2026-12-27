"""Run with python3 -m unittest discover -s <this directory>."""

import json
import unittest

from summarize import parse


def sample(mode, number, stage, ms=1):
    count = {"serial": 64, "mixed": 96}.get(stage, 0)
    return "BROKER_BENCH " + json.dumps(
        dict(mode=mode, round=number, stage=stage, ns=[ms] * count, wall_ms=ms)
    )


def cloned(labels=("previous", "jsonl", "sqlite"), tagged=True):
    lines = []
    for number in (1, 2):
        for label in labels if number == 1 else reversed(labels):
            if tagged:
                lines.append(f"BROKER_ARM {number} {label}")
            mode = "sqlite" if label == "previous" else label
            stages = ["startup", "serial", "mixed"]
            if mode == "sqlite":
                stages.insert(0, "activate")
            if number == 2:
                stages.extend(("restart", "retry"))
            for stage in stages:
                lines.append(sample(mode, number, stage, 9 if label == "previous" else 1))
    return lines + [
        "test result: ok. 1 passed",
        "test store::pairs::compare_cloned_storage ... ok",
        "test result: ok. 1 passed",
    ]


class StorageComparison(unittest.TestCase):
    def test_previous_is_not_pooled_with_candidate(self):
        data = parse(cloned())
        for mode, ms in (("previous", 9), ("sqlite", 1)):
            self.assertEqual([s["wall_ms"] for s in data[mode, "startup"]], [ms, ms])
            self.assertEqual(data[mode, "mixed"][0]["ns"], [ms] * 96)

    def test_rejects_ambiguous_or_incomplete_results(self):
        rows = cloned()
        for invalid in (
            rows[1:], rows[:-1], rows[:-2], rows[:2] + rows[3:],
            [rows[0], *rows], [*rows[:2], *rows[1:]],
            ["BROKER_ARM 3 previous", *rows[1:]],
            ["BROKER_ARM 1 jsonl", *rows[1:]],
            [*rows[:4], rows[4].replace('"ns": [9, ', '"ns": ['), *rows[5:]],
            [*rows, "test result: FAILED"],
        ):
            with self.assertRaises(ValueError):
                parse(invalid)

    def test_cloned_two_arms_with_or_without_labels(self):
        for tagged in (False, True):
            self.assertEqual(len(parse(cloned(("jsonl", "sqlite"), tagged))), 11)

    def test_legacy_growing_log(self):
        lines = [sample("sqlite", 0, "activate"), sample("shadow", 0, "shadow")]
        for mode in ("jsonl", "sqlite", "shadow"):
            lines.extend(sample(mode, 1, stage) for stage in ("startup", "serial", "mixed"))
            lines.extend(sample(mode, 2, stage) for stage in ("restart", "retry"))
        self.assertEqual(len(parse(lines + ["test result: ok."] * 2)), 17)


if __name__ == "__main__":
    unittest.main()
