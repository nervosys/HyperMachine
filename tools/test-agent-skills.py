#!/usr/bin/env python3
"""Validate AGENTS.md, CLAUDE.md, and .agents/skills/*/SKILL.md conventions."""

from pathlib import Path
import re
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent
SKILLS_DIR = REPO_ROOT / ".agents" / "skills"
LINK_RE = re.compile(r"\[[^\]]+\]\(([^)]+)\)")


def parse_frontmatter(text: str) -> dict[str, str]:
    lines = text.splitlines()
    if len(lines) < 3 or lines[0].strip() != "---":
        raise AssertionError("missing opening YAML frontmatter delimiter '---'")
    end = None
    for idx in range(1, len(lines)):
        if lines[idx].strip() == "---":
            end = idx
            break
    if end is None:
        raise AssertionError("missing closing YAML frontmatter delimiter '---'")
    meta: dict[str, str] = {}
    for line in lines[1:end]:
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        if ":" not in line:
            raise AssertionError(f"malformed frontmatter line: {line!r}")
        key, val = line.split(":", 1)
        meta[key.strip()] = val.strip().strip('"').strip("'")
    return meta


def check_relative_links(md_path: Path) -> list[str]:
    missing: list[str] = []
    text = md_path.read_text(encoding="utf-8")
    for raw_target in LINK_RE.findall(text):
        target = raw_target.strip()
        if (
            not target
            or target.startswith("#")
            or "://" in target
            or target.startswith("mailto:")
        ):
            continue
        target_path = target.split("#", 1)[0]
        if not target_path:
            continue
        resolved = (md_path.parent / target_path).resolve()
        if not resolved.exists():
            missing.append(f"{md_path.relative_to(REPO_ROOT)} -> {target}")
    return missing


class AgentNativeRepoTests(unittest.TestCase):
    def test_root_agent_docs_exist_and_use_lf(self) -> None:
        for name in ("AGENTS.md", "CLAUDE.md"):
            path = REPO_ROOT / name
            self.assertTrue(path.is_file(), f"missing {name}")
            raw = path.read_bytes()
            self.assertNotIn(b"\r\n", raw, f"{name} must use LF line endings")
            self.assertEqual([], check_relative_links(path))

    def test_claude_md_references_agents_md_and_skills(self) -> None:
        text = (REPO_ROOT / "CLAUDE.md").read_text(encoding="utf-8")
        self.assertIn("AGENTS.md", text)
        self.assertIn(".agents/skills/deploy-ironhypervisor-node/SKILL.md", text)
        self.assertIn(".agents/skills/connect-agent-harness/SKILL.md", text)

    def test_skills_have_valid_frontmatter_links_and_lf(self) -> None:
        self.assertTrue(SKILLS_DIR.is_dir(), "missing .agents/skills directory")
        skill_files = sorted(SKILLS_DIR.glob("*/SKILL.md"))
        self.assertGreaterEqual(
            len(skill_files),
            2,
            "expected at least deploy-ironhypervisor-node and connect-agent-harness skills",
        )
        names = set()
        for skill_md in skill_files:
            raw = skill_md.read_bytes()
            self.assertNotIn(
                b"\r\n",
                raw,
                f"{skill_md.relative_to(REPO_ROOT)} must use LF line endings",
            )
            meta = parse_frontmatter(raw.decode("utf-8"))
            self.assertIn("name", meta)
            self.assertIn("description", meta)
            self.assertEqual(meta["name"], skill_md.parent.name)
            self.assertGreaterEqual(len(meta["description"]), 20)
            names.add(meta["name"])
            self.assertEqual([], check_relative_links(skill_md))
        self.assertIn("deploy-ironhypervisor-node", names)
        self.assertIn("connect-agent-harness", names)


if __name__ == "__main__":
    unittest.main()
