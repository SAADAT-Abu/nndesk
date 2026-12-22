#!/usr/bin/env python3
# @author kongweiguang
"""针对 scripts/generate-release-notes.py 的自动化自检：覆盖分类、去重、摘要、补充说明与真实 git 仓库标签区间解析。"""

from __future__ import annotations

import importlib.util
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts" / "generate-release-notes.py"

spec = importlib.util.spec_from_file_location("generate_release_notes", SCRIPT)
assert spec is not None and spec.loader is not None
notes_mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(notes_mod)


def _git(repo: Path, *args: str) -> None:
    """在测试临时仓库执行 git 命令，并固定提交者身份以免受宿主机配置影响。"""
    subprocess.run(
        [
            "git",
            "-c",
            "user.name=Test User",
            "-c",
            "user.email=test@example.com",
            *args,
        ],
        cwd=repo,
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
    )


def test_classification_and_deduplication() -> None:
    """验证约定式提交分类、chore 忽略、非约定式回退与同节去重规则。"""
    assert notes_mod.classify("feat(drivers,ui): 新增独立驱动分页") == (
        "新功能",
        "新增独立驱动分页",
    )
    assert notes_mod.classify("fix(media/audio)!: 修复 5.1 混音异常") == (
        "修复",
        "修复 5.1 混音异常",
    )
    assert notes_mod.classify("docs(readme): 补充英文文档") == ("改进", "补充英文文档")
    assert notes_mod.classify("chore(release): 升级工作区版本号至 0.1.5") is None
    assert notes_mod.classify("手动调整说明") == ("改进", "手动调整说明")

    sections = notes_mod.collect_sections(
        [
            "feat(ui): 新增驱动分页",
            "feat(ui): 新增驱动分页",
            "fix(net): 修复重连竞态",
            "chore(release): bump version",
            "perf(media): 降低首帧延迟",
        ]
    )
    assert sections["新功能"] == ["新增驱动分页"]
    assert sections["修复"] == ["修复重连竞态"]
    assert sections["改进"] == ["降低首帧延迟"]


def test_git_tag_range_and_cli_outputs() -> None:
    """在临时 git 仓库中验证跨标签提交提取、补充说明拼接与双文件落盘输出。"""
    with tempfile.TemporaryDirectory(prefix="nndesk-notes-test-") as tmp:
        repo = Path(tmp) / "repo"
        repo.mkdir()
        _git(repo, "init")
        (repo / "README.md").write_text("init\n", encoding="utf-8")
        _git(repo, "add", "README.md")
        _git(repo, "commit", "-m", "feat: 初始版本")
        _git(repo, "tag", "v0.1.0")

        (repo / "README.md").write_text("v0.1.1\n", encoding="utf-8")
        _git(repo, "add", "README.md")
        _git(repo, "commit", "-m", "feat(ui): 新增独立驱动分页")
        (repo / "README.md").write_text("v0.1.1-fix\n", encoding="utf-8")
        _git(repo, "add", "README.md")
        _git(repo, "commit", "-m", "fix(transfer): 支持拖拽文件夹")
        (repo / "README.md").write_text("v0.1.1-chore\n", encoding="utf-8")
        _git(repo, "add", "README.md")
        _git(repo, "commit", "-m", "chore(release): 升级版本号至 0.1.1")
        _git(repo, "tag", "v0.1.1")

        notes_out = Path(tmp) / "release-notes.md"
        summary_out = Path(tmp) / "release-summary.txt"
        subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--tag",
                "v0.1.1",
                "--repository",
                str(repo),
                "--extra-notes",
                "本次重点完善驱动管理与拖拽传输。",
                "--out",
                str(notes_out),
                "--summary-out",
                str(summary_out),
            ],
            check=True,
        )

        markdown = notes_out.read_text(encoding="utf-8")
        assert "## nnDesk v0.1.1" in markdown
        assert "本次重点完善驱动管理与拖拽传输。" in markdown
        assert "### 新功能\n\n- 新增独立驱动分页" in markdown
        assert "### 修复\n\n- 支持拖拽文件夹" in markdown
        assert "初始版本" not in markdown
        assert "升级版本号" not in markdown
        assert "### 改进" not in markdown
        assert "nnDesk-v0.1.1-windows-x86_64-setup.exe" in markdown
        assert "nnDesk-v0.1.1-macos-aarch64.dmg" in markdown
        assert "nnDesk-v0.1.1-macos-aarch64.app.tar.gz" in markdown
        assert "nnDesk-v0.1.1-macos-x86_64.dmg" in markdown
        assert "nnDesk-v0.1.1-macos-x86_64.app.tar.gz" in markdown
        assert "macOS 13.0" in markdown
        assert "14.2+" in markdown
        assert "ad-hoc" in markdown
        assert "移除对应旧条目" in markdown
        assert "重新添加并授权当前 nnDesk" in markdown
        assert "tccutil reset" in markdown
        assert "SmartScreen" in markdown
        assert "compare/v0.1.0...v0.1.1" in markdown

        summary = summary_out.read_text(encoding="utf-8")
        summary_lines = [line for line in summary.splitlines() if line.strip()]
        assert summary_lines[0] == "本次重点完善驱动管理与拖拽传输。"
        assert "[新功能] 新增独立驱动分页" in summary_lines
        assert "[修复] 支持拖拽文件夹" in summary_lines


def main() -> None:
    """运行全部发布说明生成器自检用例。"""
    test_classification_and_deduplication()
    test_git_tag_range_and_cli_outputs()
    print("generate-release-notes.py self-tests passed.")


if __name__ == "__main__":
    main()
