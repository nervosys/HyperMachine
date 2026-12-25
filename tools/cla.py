#!/usr/bin/env python3
"""Contributor License Agreement check, run by .github/workflows/cla.yml.

  cla.py check   on `pull_request`: exit 1 unless everyone behind the pull
                 request has signed. Needs only a read token.
  cla.py sign    on `issue_comment`: record a signature, or on `recheck` do
                 nothing but run the failed check again.

Signatures are in signatures/cla.json on the unprotected branch
`cla-signatures`, in the format the CLA Assistant action used, and are matched
by account number, which unlike a login never changes hands. Anything unexpected (an
unreadable file, an API error) is a failure and never counts as signed.
"""

import base64
import json
import os
import re
import sys
import time
import urllib.error
import urllib.request

PHRASE = "I have read the CLA Document and I hereby sign the CLA"
BRANCH = "cla-signatures"
PATH = "signatures/cla.json"
WORKFLOW = "cla.yml"
# By account number: a commit's author is only an email address, so it could
# claim to be a bot, but whoever opened the pull request is checked as well.
BOTS = {49699333: "dependabot[bot]", 41898282: "github-actions[bot]"}
MAX_COMMITS = 250  # GitHub lists no more of a pull request's commits than this


class ApiError(Exception):
    def __init__(self, status, text):
        super().__init__(f"GitHub answered {status}: {text[:300]}")
        self.status = status


def github(method, path, body=None):
    """One call to GitHub's API, below /repos/{owner}/{repo}."""
    request = urllib.request.Request(
        f"{os.environ['GITHUB_API_URL']}/repos/{os.environ['GITHUB_REPOSITORY']}{path}",
        method=method,
        data=None if body is None else json.dumps(body).encode(),
        headers={
            "authorization": f"Bearer {os.environ['GITHUB_TOKEN']}",
            "accept": "application/vnd.github+json",
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            data = response.read()
    except urllib.error.HTTPError as error:
        raise ApiError(error.code, error.read().decode(errors="replace")) from None
    return json.loads(data) if data else None


def load(api):
    """The signatures file, and the blob it came from."""
    found = api("GET", f"/contents/{PATH}?ref={BRANCH}")
    document = json.loads(base64.b64decode(found["content"]))
    entries = document["signedContributors"]
    if not isinstance(entries, list) or any(type(e["id"]) is not int for e in entries):
        raise ValueError(f"{PATH} is not a list of signatures")
    return document, found["sha"]


def people(api, number):
    """Who must have signed: {id: login}, and the commits of no known account."""
    pull = api("GET", f"/pulls/{number}")
    if pull["commits"] > MAX_COMMITS:
        raise ValueError(f"more than {MAX_COMMITS} commits: too many to check")
    who, unknown = {pull["user"]["id"]: pull["user"]["login"]}, []
    commits, page = [], 1
    while len(commits) < pull["commits"]:
        part = api("GET", f"/pulls/{number}/commits?per_page=100&page={page}")
        if not part:
            raise ValueError("GitHub did not list every commit")
        commits, page = commits + part, page + 1
    for commit in commits:
        author = commit.get("author") or {}
        if "id" in author:
            who[author["id"]] = author["login"]
        else:
            unknown.append(commit["sha"][:10])
    return {i: login for i, login in who.items() if i not in BOTS}, unknown


def check(api, event):
    """The lines to show, and whether the pull request may pass."""
    repository = event["repository"]
    who, unknown = people(api, event["pull_request"]["number"])
    signed = {entry["id"] for entry in load(api)[0]["signedContributors"]}
    missing = sorted(login for i, login in who.items() if i not in signed)
    lines = []
    if missing:
        lines += [
            f"Not signed yet: {', '.join(missing)}.",
            f"Please read {repository['html_url']}/blob/{repository['default_branch']}/CLA.md"
            " and then post this as a comment on the pull request:",
            PHRASE,
            "Each of them needs to do so once, from their own account.",
        ]
    if unknown:
        lines += [
            f"No GitHub account matches the author of: {', '.join(unknown)}.",
            "Add that email address to your GitHub account, or correct the commit's author,"
            " and then comment: recheck",
        ]
    return lines or ["Everyone behind this pull request has signed the CLA."], not lines


def record(api, entry, pause=time.sleep):
    """Add a signature. False if that account had signed already."""
    for attempt in range(5):
        document, blob = load(api)
        if any(e["id"] == entry["id"] for e in document["signedContributors"]):
            return False
        document["signedContributors"].append(entry)
        try:
            api("PUT", f"/contents/{PATH}", {
                "message": f"{entry['name']} has signed the CLA in #{entry['pullRequestNo']}",
                "content": base64.b64encode(json.dumps(document, indent=2).encode()).decode(),
                "sha": blob,
                "branch": BRANCH,
            })
            return True
        except ApiError as error:
            # Someone else signed in between: read the file again.
            if error.status not in (409, 422) or attempt == 4:
                raise
            pause(1 + attempt)


def sign(api, event, pause=time.sleep):
    """Act on a comment. Returns what was done."""
    comment, issue = event["comment"], event["issue"]
    text, user = comment["body"].strip(), comment["user"]
    if "pull_request" not in issue or issue["state"] != "open" or text not in (PHRASE, "recheck"):
        return "nothing to do"
    number, done = issue["number"], "checking again"
    if text == PHRASE:
        # Only their own signature, and only where one is asked for.
        if user["id"] not in people(api, number)[0]:
            return f"{user['login']} has no part in #{number}: nothing recorded"
        added = record(api, {
            "name": user["login"],
            "id": user["id"],
            "comment_id": comment["id"],
            "created_at": comment["created_at"],
            "repoId": event["repository"]["id"],
            "pullRequestNo": number,
        }, pause)
        done = f"{user['login']} {'has signed' if added else 'had signed already'}"
    head = api("GET", f"/pulls/{number}")["head"]["sha"]
    if not re.fullmatch(r"[0-9a-f]{40,64}", head):
        raise ValueError("not a commit")
    runs = api("GET", f"/actions/workflows/{WORKFLOW}/runs?event=pull_request&head_sha={head}")
    for run in runs["workflow_runs"]:
        if run["conclusion"] == "failure":
            api("POST", f"/actions/runs/{run['id']}/rerun-failed-jobs")
            done += f"; run {run['id']} started again"
    return done


def main():
    with open(os.environ["GITHUB_EVENT_PATH"], encoding="utf-8") as file:
        event = json.load(file)
    if sys.argv[1:] == ["sign"]:
        print(sign(github, event))
        return 0
    if sys.argv[1:] != ["check"]:
        sys.exit(__doc__)
    lines, passed = check(github, event)
    print("\n".join(lines))
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as file:
        file.write("\n\n".join(lines) + "\n")
    if not passed:
        print("::error title=CLA::" + "%0A".join(lines))
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
