#!/usr/bin/env python3
"""Verify who the CLA check lets through, and what a comment may record."""
import base64
import importlib.util
import json
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location("cla", Path(__file__).with_name("cla.py"))
cla = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cla)

HEAD = "a" * 40
ANN, BOB, EVE = {"id": 1, "login": "ann"}, {"id": 2, "login": "bob"}, {"id": 3, "login": "eve"}
BOT = {"id": 49699333, "login": "dependabot[bot]"}
REPOSITORY = {"id": 9, "html_url": "https://example.test/r", "default_branch": "master"}


class Fake:
    """GitHub with one pull request, #5, and a signatures file."""

    def __init__(self, author, commits, signed=(), conflicts=0, file=None):
        self.author, self.commits, self.conflicts = author, commits, conflicts
        self.file = file or {"signedContributors": [{"name": "x", "id": i} for i in signed]}
        self.written, self.rerun, self.count = [], [], len(commits)

    def __call__(self, method, path, body=None):
        if method == "GET" and path == "/contents/signatures/cla.json?ref=cla-signatures":
            return {"sha": "blob", "content": base64.b64encode(json.dumps(self.file).encode()).decode()}
        if method == "PUT" and path == "/contents/signatures/cla.json":
            assert body["branch"] == "cla-signatures" and body["sha"] == "blob"
            if self.conflicts:
                self.conflicts -= 1
                raise cla.ApiError(409, "conflict")
            self.file = json.loads(base64.b64decode(body["content"]))
            return self.written.append(self.file["signedContributors"][-1])
        if path == "/pulls/5":
            return {"user": self.author, "commits": self.count, "head": {"sha": HEAD}}
        if path.startswith("/pulls/5/commits?per_page=100&page="):
            first = 100 * (int(path.rsplit("=", 1)[1]) - 1)
            return [{"sha": f"{first + n:040x}", "author": a}
                    for n, a in enumerate(self.commits[first:first + 100])]
        if path == f"/actions/workflows/cla.yml/runs?event=pull_request&head_sha={HEAD}":
            return {"workflow_runs": [{"id": 70, "conclusion": "success"}, {"id": 71, "conclusion": "failure"}]}
        if method == "POST" and path.startswith("/actions/runs/"):
            return self.rerun.append(path)
        raise AssertionError((method, path))


def check(fake):
    lines, passed = cla.check(fake, {"repository": REPOSITORY, "pull_request": {"number": 5}})
    return "\n".join(lines), passed


def comment(fake, user, body, **issue):
    event = {"repository": REPOSITORY,
             "issue": {"number": 5, "state": "open", "pull_request": {}, **issue},
             "comment": {"id": 8, "created_at": "2026-12-24T00:00:00Z", "body": body, "user": user}}
    return cla.sign(fake, event, pause=lambda seconds: None)


class CheckTests(unittest.TestCase):
    def test_everyone_signed(self):
        self.assertTrue(check(Fake(ANN, [ANN, BOB], signed=(1, 2)))[1])

    def test_the_opener_and_every_author_must_have_signed(self):
        for opener, authors, signed, missing in [
            (ANN, [ANN], (), "ann"),
            (ANN, [ANN, BOB], (1,), "bob"),
            (EVE, [ANN], (1,), "eve"),  # someone else's commits
            (EVE, [BOT], (), "eve"),  # a commit that claims a bot's address
        ]:
            text, passed = check(Fake(opener, authors, signed))
            self.assertFalse(passed)
            self.assertIn(f"Not signed yet: {missing}.", text)
            self.assertIn(cla.PHRASE, text)

    def test_a_name_is_not_a_signature(self):
        file = {"signedContributors": [{"name": "ann", "id": 77}]}
        self.assertFalse(check(Fake(ANN, [ANN], file=file))[1])

    def test_a_bot_needs_no_signature(self):
        self.assertTrue(check(Fake(BOT, [BOT]))[1])

    def test_a_commit_of_no_account_fails(self):
        for nobody in (None, {}):
            text, passed = check(Fake(ANN, [ANN, nobody], signed=(1,)))
            self.assertFalse(passed)
            self.assertIn("No GitHub account matches", text)

    def test_the_last_page_of_commits_counts(self):
        self.assertFalse(check(Fake(ANN, [ANN] * 100 + [BOB], signed=(1,)))[1])

    def test_an_incomplete_or_unreadable_answer_is_an_error(self):
        fake = Fake(ANN, [ANN], signed=(1,))
        for fake.count in (2, 251):
            self.assertRaises(ValueError, check, fake)
        for bad in ({"signedContributors": {}}, {"signedContributors": [{"id": "1"}]}):
            self.assertRaises(ValueError, check, Fake(ANN, [ANN], file=bad))
        self.assertRaises(KeyError, check, Fake(ANN, [ANN], file={"other": 1}))


class SignTests(unittest.TestCase):
    def test_a_signature_is_recorded_and_the_check_run_again(self):
        fake = Fake(ANN, [ANN])
        comment(fake, ANN, f" {cla.PHRASE}\r\n")
        self.assertEqual(fake.written, [{"name": "ann", "id": 1, "comment_id": 8, "repoId": 9,
                                         "created_at": "2026-12-24T00:00:00Z", "pullRequestNo": 5}])
        self.assertEqual(fake.rerun, ["/actions/runs/71/rerun-failed-jobs"])
        self.assertTrue(check(fake)[1])

    def test_earlier_signatures_are_kept_and_not_repeated(self):
        fake = Fake(ANN, [ANN, BOB], signed=(2,))
        comment(fake, BOB, cla.PHRASE)
        self.assertEqual(fake.written, [])
        comment(fake, ANN, cla.PHRASE)
        self.assertEqual([e["id"] for e in fake.file["signedContributors"]], [2, 1])

    def test_only_those_asked_can_sign(self):
        fake = Fake(ANN, [ANN])
        comment(fake, EVE, cla.PHRASE)
        self.assertEqual((fake.written, fake.rerun), ([], []))

    def test_only_the_exact_sentence_signs(self):
        for body in (f"I will not say: {cla.PHRASE}", f"> {cla.PHRASE}", cla.PHRASE.lower(), "please recheck", ""):
            fake = Fake(ANN, [ANN])
            comment(fake, ANN, body)
            self.assertEqual((fake.written, fake.rerun), ([], []), body)

    def test_recheck_records_nothing(self):
        fake = Fake(ANN, [ANN])
        comment(fake, ANN, "recheck")
        self.assertEqual((fake.written, len(fake.rerun)), ([], 1))

    def test_a_closed_pull_request_records_nothing(self):
        fake = Fake(ANN, [ANN])
        comment(fake, ANN, cla.PHRASE, state="closed")
        self.assertEqual(fake.written, [])

    def test_two_signing_at_once(self):
        fake = Fake(ANN, [ANN], conflicts=2)
        comment(fake, ANN, cla.PHRASE)
        self.assertEqual(len(fake.written), 1)
        self.assertRaises(cla.ApiError, comment, Fake(ANN, [ANN], conflicts=9), ANN, cla.PHRASE)


if __name__ == "__main__":
    unittest.main()
