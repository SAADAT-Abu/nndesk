#!/usr/bin/env python3
# @author kongweiguang
"""按约定式提交生成 nnDesk 发布说明（Markdown）与自更新清单摘要（纯文本）。

设计原因：GitHub CLI 的 `--generate-notes` 仅汇总已合并 Pull Request；当版本直接从
`main` 分支提交并打标签发布时，会自动退化成仅含 Full Changelog 链接的空白描述。
参考 Kerminal 的按标签区间自动分类提交与 Gmark 的安装包说明和可选补充说明，统一生成
GitHub Release 正文与 `nndesk-update-manifest.json` 摘要，避免两处说明脱节。
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

REPOSITORY_SLUG = "kongweiguang/nndesk"

# 分节顺序同时决定发布说明展示顺序，保持“新功能、改进、修复”的阅读习惯。
SECTION_ORDER = ("新功能", "改进", "修复")

# 约定式提交类型到分节的映射；chore 仅记录版本号提升与仓库杂务，不进入面向用户的发布说明。
CATEGORY_BY_TYPE = {
    "feat": "新功能",
    "fix": "修复",
    "perf": "改进",
    "refactor": "改进",
    "docs": "改进",
    "build": "改进",
    "test": "改进",
    "ci": "改进",
    "style": "改进",
    "revert": "改进",
}

# 匹配 "type(scope)!: summary"；scope 与破坏性标记对终端用户无额外价值，仅保留摘要正文。
SUBJECT_PATTERN = re.compile(r"^(?P<type>[a-z]+)(?:\([^)]*\))?!?:\s*(?P<summary>\S.*)$")

# 未按约定式提交书写的标题归入“改进”，防止真实变更被静默丢弃。
FALLBACK_SECTION = "改进"

# 更新清单摘要最多保留条目数，避免签名字节膨胀并贴合设置页最多 3 行摘要的展示定位。
MAX_SUMMARY_ITEMS = 6

NOTICE_LINES = (
    "### 注意",
    "",
    "- **Windows 签名提示**：系统安装包当前未做 Authenticode 代码签名，安装或运行时可能触发 SmartScreen 提示。",
    "- **macOS 签名提示**：macOS 版本当前采用 ad-hoc 签名，尚未使用 Apple Developer ID 签名及公证。首次打开需在「系统设置 → 隐私与安全性」中手动允许或在 Finder 中右键打开。",
    "- **macOS 升级后重新授权**：覆盖安装或应用内更新后，系统可能要求重新授权。若已有授权失效，请退出 nnDesk，在「系统设置 → 隐私与安全性」的「屏幕录制」和「辅助功能」中移除对应旧条目，重新添加并授权当前 nnDesk，然后重新启动应用（排查时亦可按需使用 `tccutil reset` 仅重置对应服务下的 `com.kongweiguang.nndesk`）。",
    "- 应用内自更新会在安装前校验 Ed25519 签名清单与安装包 SHA-256 摘要；下载后亦可使用 `SHA256SUMS.txt` 手动校验。",
    "- nnDesk 采用 `GPL-3.0-or-later` 开源协议，可选配套自建服务端 [nnDesk Server](https://github.com/kongweiguang/nndesk-server) 与移动端 [nnDesk Mobile](https://github.com/kongweiguang/nndesk-mobile)。",
)


def classify(subject: str) -> tuple[str, str] | None:
    """将单条提交标题映射为 `(分节, 摘要)`；返回 None 表示该提交不进入发布说明。

    约束：只解析标题行而不读取提交正文，避免将内部排查日志暴露到公开发布说明中。
    """
    trimmed = subject.strip()
    if not trimmed:
        return None
    match = SUBJECT_PATTERN.match(trimmed)
    if match is None:
        return (FALLBACK_SECTION, trimmed)
    section = CATEGORY_BY_TYPE.get(match.group("type"))
    if section is None:
        return None
    return (section, match.group("summary").strip())


def collect_sections(subjects: list[str]) -> dict[str, list[str]]:
    """按分节聚合提交摘要，保持提交出现顺序并按分节去重。

    取舍：按首次出现顺序去重而不排序，保留时间线上下文，同时避免重建标签或 cherry-pick
    产生重复条目。
    """
    sections: dict[str, list[str]] = {section: [] for section in SECTION_ORDER}
    for subject in subjects:
        classified = classify(subject)
        if classified is None:
            continue
        section, summary = classified
        entries = sections.setdefault(section, [])
        if summary not in entries:
            entries.append(summary)
    return sections


def render_download_section(tag: str) -> list[str]:
    """生成对应版本标签的四平台安装包与校验文件清单。"""
    return [
        "### 下载与安装",
        "",
        f"- **Windows x64**：`nnDesk-{tag}-windows-x86_64-setup.exe`（Inno Setup 安装包，含桌面客户端与可选 `nndesk-host` 系统服务）",
        f"- **macOS Apple Silicon**：`nnDesk-{tag}-macos-aarch64.dmg`（最低 macOS 13.0，系统音频采集需 macOS 14.2+；打开 DMG 拖入 Applications，`nnDesk-{tag}-macos-aarch64.app.tar.gz` 供应用内自更新使用）",
        f"- **macOS Intel (x64)**：`nnDesk-{tag}-macos-x86_64.dmg`（最低 macOS 13.0，系统音频采集需 macOS 14.2+；打开 DMG 拖入 Applications，`nnDesk-{tag}-macos-x86_64.app.tar.gz` 供应用内自更新使用）",
        f"- **Linux x64**：`nnDesk-{tag}-linux-x86_64.AppImage`（可直接运行与自更新）或 `nnDesk-{tag}-linux-x86_64.deb`（Debian / Ubuntu 安装包）",
        "- **签名清单与校验**：`nndesk-update-manifest.json`（Ed25519 签名自更新清单）与 `SHA256SUMS.txt`",
    ]


def render_markdown(
    tag: str,
    version: str,
    sections: dict[str, list[str]],
    source_commit: str,
    previous_tag: str | None = None,
    extra_notes: str = "",
) -> str:
    """渲染完整的 GitHub Release Markdown 正文，自动省略无条目的空分节。

    设计原因：变更内容置顶，下载安装与安全提示置后，符合读者“先看改了什么、再看怎么装”
    的阅读路径；末尾保留 Full Changelog 对比链接与提交 SHA，便于追溯源码快照。
    """
    prerelease = "-" in version
    lines = [f"## nnDesk {tag}", ""]
    if prerelease:
        lines.append(
            "这是 nnDesk 预发布测试版本，基于 Rust + GPUI + Iroh 1.5 QUIC 打造，适合提前体验与回归验证。"
        )
    else:
        lines.append(
            "基于 Rust + GPUI + Iroh 1.5 QUIC 打造的开源原生超低延迟远程桌面软件。"
        )

    cleaned_extra = extra_notes.strip()
    if cleaned_extra:
        lines.extend(["", cleaned_extra])

    populated = [section for section in SECTION_ORDER if sections.get(section)]
    if populated:
        for section in populated:
            lines.extend(["", f"### {section}", ""])
            lines.extend(f"- {entry}" for entry in sections[section])
    elif not cleaned_extra:
        lines.extend(["", "本次发布主要包含版本维护与构建更新。"])

    lines.extend(["", *render_download_section(tag), "", *NOTICE_LINES])

    footer: list[str] = []
    if previous_tag:
        footer.append(
            f"**Full Changelog**: https://github.com/{REPOSITORY_SLUG}/compare/{previous_tag}...{tag}"
        )
    footer.append(f"提交：`{source_commit}`")
    lines.extend(["", *footer])
    return "\n".join(lines) + "\n"


def render_updater_summary(
    version: str,
    sections: dict[str, list[str]],
    extra_notes: str = "",
) -> str:
    """生成写入 Ed25519 签名更新清单的精简纯文本更新摘要。

    约束：客户端设置页仅展示前 3 行非空文本（单行截断 120 字符），因此去除 Markdown
    标题语法并优先保留手动补充说明或按“新功能 → 修复 → 改进”提炼的核心变更。
    """
    lines: list[str] = []
    for raw in extra_notes.splitlines():
        stripped = raw.strip().lstrip("#").strip()
        if stripped:
            lines.append(stripped)
            if len(lines) >= MAX_SUMMARY_ITEMS:
                return "\n".join(lines) + "\n"

    for section in ("新功能", "修复", "改进"):
        for entry in sections.get(section, ()):
            lines.append(f"[{section}] {entry}")
            if len(lines) >= MAX_SUMMARY_ITEMS:
                return "\n".join(lines) + "\n"

    if not lines:
        lines.append(f"nnDesk v{version} 版本维护与构建更新。")
    return "\n".join(lines) + "\n"


def _git(arguments: list[str], repository: Path) -> subprocess.CompletedProcess[str]:
    """在目标仓库以 UTF-8 解码执行 git 子进程，避免 Windows 默认代码页损坏中文提交标题。"""
    return subprocess.run(
        ["git", *arguments],
        cwd=repository,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )


def resolve_previous_tag(tag: str, repository: Path) -> str | None:
    """定位当前标签之前最近的一个 `v*` 发布标签；首个版本或浅克隆不可达时返回 None。"""
    result = _git(
        ["describe", "--tags", "--abbrev=0", "--match", "v*", f"{tag}^"],
        repository,
    )
    if result.returncode != 0:
        return None
    return result.stdout.strip() or None


def collect_subjects(tag: str, previous_tag: str | None, repository: Path) -> list[str]:
    """读取当前发布区间内的非合并提交标题；若不存在上一标签则取该标签可达的全部提交。"""
    revision = f"{previous_tag}..{tag}" if previous_tag else tag
    result = _git(["log", "--no-merges", "--pretty=format:%s", revision], repository)
    if result.returncode != 0:
        raise SystemExit(f"git log failed for {revision}: {result.stderr.strip()}")
    return [line for line in result.stdout.splitlines() if line.strip()]


def resolve_commit(tag: str, repository: Path) -> str:
    """解析发布标签指向的完整提交哈希，写入发布说明便于核对源码快照。"""
    result = _git(["rev-parse", f"{tag}^{{commit}}"], repository)
    if result.returncode != 0:
        raise SystemExit(f"git rev-parse failed for {tag}: {result.stderr.strip()}")
    return result.stdout.strip()


def build_notes(
    tag: str,
    version: str,
    repository: Path,
    extra_notes: str = "",
) -> tuple[str, str]:
    """基于仓库真实提交历史生成 `(完整 Markdown 发布说明, 更新清单纯文本摘要)`。"""
    previous_tag = resolve_previous_tag(tag, repository)
    subjects = collect_subjects(tag, previous_tag, repository)
    sections = collect_sections(subjects)
    source_commit = resolve_commit(tag, repository)
    markdown = render_markdown(
        tag=tag,
        version=version,
        sections=sections,
        source_commit=source_commit,
        previous_tag=previous_tag,
        extra_notes=extra_notes,
    )
    summary = render_updater_summary(
        version=version,
        sections=sections,
        extra_notes=extra_notes,
    )
    return markdown, summary


def main(argv: list[str] | None = None) -> int:
    """命令行入口：同时支持 CI 落盘（Markdown + 更新摘要）与本地终端预览。"""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", required=True, help="Release tag, e.g. v0.1.5")
    parser.add_argument(
        "--version",
        help="SemVer version; defaults to tag without leading 'v'",
    )
    parser.add_argument(
        "--repository",
        default=".",
        help="Git repository root; defaults to current directory",
    )
    parser.add_argument(
        "--extra-notes",
        default="",
        help="Optional extra Markdown notes prepended above auto-classified commits",
    )
    parser.add_argument(
        "--out",
        help="Output path for Markdown release notes; writes to stdout when omitted",
    )
    parser.add_argument(
        "--summary-out",
        help="Optional output path for concise plain-text updater manifest notes",
    )
    arguments = parser.parse_args(argv)

    repository = Path(arguments.repository).resolve()
    version = arguments.version or arguments.tag.lstrip("v")
    markdown, summary = build_notes(
        tag=arguments.tag,
        version=version,
        repository=repository,
        extra_notes=arguments.extra_notes,
    )

    if arguments.out:
        output = Path(arguments.out)
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_text(markdown, encoding="utf-8", newline="\n")
    else:
        sys.stdout.write(markdown)

    if arguments.summary_out:
        summary_output = Path(arguments.summary_out)
        summary_output.parent.mkdir(parents=True, exist_ok=True)
        summary_output.write_text(summary, encoding="utf-8", newline="\n")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
