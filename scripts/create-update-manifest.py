#!/usr/bin/env python3
# @author kongweiguang

"""生成并自验签 nnDesk Ed25519 更新清单（SignedEnvelopeV1 + UpdateManifestV1）。"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import re
import shutil
import subprocess
import tempfile
from datetime import datetime, timezone
from pathlib import Path


APP_ID = "nndesk"
SCHEMA_VERSION = 1
SIGNATURE_ALGORITHM = "Ed25519"
DOWNLOAD_URL_BASE = "https://github.com/kongweiguang/nndesk/releases/download"
MAX_ARCHIVE_BYTES = 512 * 1024 * 1024
MAX_PAYLOAD_BYTES = 128 * 1024
MAX_ENVELOPE_BYTES = 256 * 1024
# RFC 8410 Ed25519 SubjectPublicKeyInfo DER 固定 12 字节头部，紧随 32 字节原始公钥。
ED25519_SPKI_PREFIX = bytes.fromhex("302a300506032b6570032100")
VERSION_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?$")

# 平台键 -> (紧跟在 nnDesk-{release_tag}- 之后的自更新产物后缀, archive_format)
PLATFORM_ARTIFACTS: dict[str, tuple[str, str]] = {
    "windows-x86_64": ("windows-x86_64-setup.exe", "windows-setup-exe"),
    "macos-aarch64": ("macos-aarch64.app.tar.gz", "macos-app-tar-gz"),
    "macos-x86_64": ("macos-x86_64.app.tar.gz", "macos-app-tar-gz"),
    "linux-x86_64": ("linux-x86_64.AppImage", "linux-app-image"),
}

# 与自更新产物同步发布的用户安装器（DMG / DEB），发布前统一核验齐全。
COMPANION_INSTALLER_SUFFIXES: tuple[str, ...] = (
    "macos-aarch64.dmg",
    "macos-x86_64.dmg",
    "linux-x86_64.deb",
)


def resolve_openssl() -> str:
    """定位系统 OpenSSL 可执行文件。

    设计原因：脚本仅依赖 Python 标准库与系统 OpenSSL，不引入第三方密码学包；
    优先读取 NNDESK_OPENSSL 覆盖路径，其次查 PATH，最后兼容 Windows Git 内置 OpenSSL。
    """
    explicit = os.environ.get("NNDESK_OPENSSL")
    if explicit:
        path = Path(explicit)
        if path.is_file():
            return str(path)
        raise SystemExit(f"NNDESK_OPENSSL does not point to an existing executable: {explicit}")

    discovered = shutil.which("openssl")
    if discovered:
        return discovered

    candidates: list[Path] = []
    for variable in ("ProgramFiles", "ProgramFiles(x86)"):
        root = os.environ.get(variable)
        if root:
            candidates.append(Path(root) / "Git" / "usr" / "bin" / "openssl.exe")
    candidates.append(Path("C:/Program Files/Git/usr/bin/openssl.exe"))
    for candidate in candidates:
        if candidate.is_file():
            return str(candidate)

    raise SystemExit(
        "OpenSSL was not found; install it, add it to PATH, or set NNDESK_OPENSSL"
    )


def run_openssl(openssl_bin: str, args: list[str]) -> None:
    """执行 OpenSSL 子进程并在失败时输出 stderr 诊断信息。

    约束：不经过 shell 解析，避免路径或参数注入；失败立即中止发布流程。
    """
    completed = subprocess.run(
        [openssl_bin, *args],
        check=False,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if completed.returncode != 0:
        stderr_text = completed.stderr.decode("utf-8", errors="replace").strip()
        raise SystemExit(
            f"openssl {' '.join(args[:2])} failed (exit {completed.returncode}): {stderr_text}"
        )


def sha256_file(path: Path) -> str:
    """按 1 MiB 分块流式计算归档文件的 SHA-256 小写十六进制摘要。

    取舍：流式读取避免大体积发布包一次性占满 CI 内存。
    """
    digest = hashlib.sha256()
    with path.open("rb") as artifact:
        for chunk in iter(lambda: artifact.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest().lower()


def decode_public_key(encoded: str) -> bytes:
    """严格解码 Base64 编码的 32 字节原始 Ed25519 公钥。

    约束：与 Rust 端 `verifying_key_from_base64` 对齐，先去首尾空白再做严格标准 Base64 解码。
    """
    trimmed = encoded.strip()
    if not trimmed:
        raise SystemExit("public key base64 must not be empty")
    try:
        key = base64.b64decode(trimmed, validate=True)
    except ValueError as error:
        raise SystemExit(f"invalid public key base64: {error}") from error
    if len(key) != 32:
        raise SystemExit(
            f"Ed25519 public key must decode to exactly 32 bytes, got {len(key)}"
        )
    return key


def collect_platform_assets(
    dist: Path, release_tag: str, *, verify_companion_installers: bool = False
) -> dict[str, dict[str, object]]:
    """校验四平台自更新安装产物全部存在且非空，并构造与 Rust `UpdatePlatformAsset` 一致的元数据。

    约束：缺失任一平台、空文件或超过客户端 512 MiB 上限均立即失败，防止发布残缺清单；
    当 `verify_companion_installers=True` 时同步校验 DMG/DEB 用户安装包存在且非空。
    """
    if not dist.is_dir():
        raise SystemExit(f"dist directory does not exist: {dist}")

    platforms: dict[str, dict[str, object]] = {}
    for platform_key, (suffix, archive_format) in PLATFORM_ARTIFACTS.items():
        filename = f"nnDesk-{release_tag}-{suffix}"
        path = dist / filename
        if not path.is_file():
            raise SystemExit(f"required release artifact is missing: {path}")
        size = path.stat().st_size
        if size <= 0:
            raise SystemExit(f"required release artifact is empty: {path}")
        if size > MAX_ARCHIVE_BYTES:
            raise SystemExit(
                f"release artifact exceeds {MAX_ARCHIVE_BYTES} bytes limit: {path} ({size} bytes)"
            )
        platforms[platform_key] = {
            "url": f"{DOWNLOAD_URL_BASE}/{release_tag}/{filename}",
            "sha256": sha256_file(path),
            "size": size,
            "archive_format": archive_format,
        }

    if verify_companion_installers:
        for suffix in COMPANION_INSTALLER_SUFFIXES:
            filename = f"nnDesk-{release_tag}-{suffix}"
            path = dist / filename
            if not path.is_file():
                raise SystemExit(f"required companion installer is missing: {path}")
            if path.stat().st_size <= 0:
                raise SystemExit(f"required companion installer is empty: {path}")

    return platforms


def sign_and_verify_envelope(
    payload: dict[str, object],
    private_key: Path,
    public_key: bytes,
) -> dict[str, object]:
    """对紧凑 UTF-8 载荷字节执行 Ed25519 签名、公私钥一致性核对与 OpenSSL 自验签。

    设计原因：Rust 客户端对 Base64 解码后的原始 payload 字节执行 `verify_strict`，
    因此脚本必须以 `-rawin` 直接签名原始字节，并在产出前验证私钥派生公钥与配置公钥一致且验签通过。
    """
    if not private_key.is_file():
        raise SystemExit(f"private key file does not exist: {private_key}")

    payload_bytes = json.dumps(
        payload,
        ensure_ascii=False,
        sort_keys=True,
        separators=(",", ":"),
    ).encode("utf-8")
    if not payload_bytes or len(payload_bytes) > MAX_PAYLOAD_BYTES:
        raise SystemExit(
            f"manifest payload size out of bounds (1..={MAX_PAYLOAD_BYTES}): {len(payload_bytes)}"
        )

    openssl_bin = resolve_openssl()
    with tempfile.TemporaryDirectory(prefix="nndesk-update-sign-") as temp_dir:
        temp_path = Path(temp_dir)
        payload_path = temp_path / "payload.json"
        signature_path = temp_path / "signature.bin"
        public_der_path = temp_path / "public.der"

        payload_path.write_bytes(payload_bytes)

        run_openssl(
            openssl_bin,
            [
                "pkeyutl",
                "-sign",
                "-rawin",
                "-inkey",
                str(private_key),
                "-in",
                str(payload_path),
                "-out",
                str(signature_path),
            ],
        )

        run_openssl(
            openssl_bin,
            [
                "pkey",
                "-in",
                str(private_key),
                "-pubout",
                "-outform",
                "DER",
                "-out",
                str(public_der_path),
            ],
        )

        public_der = public_der_path.read_bytes()
        expected_der_len = len(ED25519_SPKI_PREFIX) + 32
        if len(public_der) != expected_der_len or not public_der.startswith(
            ED25519_SPKI_PREFIX
        ):
            raise SystemExit(
                "private key is not a valid Ed25519 key (unexpected SubjectPublicKeyInfo DER)"
            )
        if public_der[-32:] != public_key:
            raise SystemExit(
                "private key does not match the configured --public-key-base64"
            )

        run_openssl(
            openssl_bin,
            [
                "pkeyutl",
                "-verify",
                "-rawin",
                "-pubin",
                "-inkey",
                str(public_der_path),
                "-keyform",
                "DER",
                "-in",
                str(payload_path),
                "-sigfile",
                str(signature_path),
            ],
        )

        signature = signature_path.read_bytes()

    if len(signature) != 64:
        raise SystemExit(f"Ed25519 signature must be 64 bytes, got {len(signature)}")

    return {
        "schema_version": SCHEMA_VERSION,
        "algorithm": SIGNATURE_ALGORITHM,
        "payload": base64.b64encode(payload_bytes).decode("ascii"),
        "signature": base64.b64encode(signature).decode("ascii"),
    }


def write_envelope(path: Path, envelope: dict[str, object]) -> None:
    """将已自验签的 `SignedEnvelopeV1` JSON 以 UTF-8 LF 格式写入目标文件。

    约束：校验最终信封体积不超过客户端 `MAX_ENVELOPE_BYTES`（256 KiB）上限。
    """
    rendered = json.dumps(envelope, ensure_ascii=False, indent=2) + "\n"
    encoded = rendered.encode("utf-8")
    if len(encoded) > MAX_ENVELOPE_BYTES:
        raise SystemExit(
            f"signed envelope exceeds {MAX_ENVELOPE_BYTES} bytes limit ({len(encoded)} bytes)"
        )
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(rendered, encoding="utf-8", newline="\n")


def parse_args() -> argparse.Namespace:
    """解析命令行参数，明确区分必需发布元数据与可选发布说明/暂停开关。"""
    parser = argparse.ArgumentParser(
        description="Create and self-verify nnDesk Ed25519 signed update manifest (v1)."
    )
    parser.add_argument("--version", required=True, help="SemVer version, e.g. 0.1.0")
    parser.add_argument(
        "--release-tag", required=True, help="Git release tag, must equal v<version>"
    )
    parser.add_argument(
        "--dist",
        type=Path,
        required=True,
        help="Directory containing all four platform release archives",
    )
    parser.add_argument(
        "--private-key",
        type=Path,
        required=True,
        help="Path to PKCS#8 Ed25519 private key PEM file",
    )
    parser.add_argument(
        "--public-key-base64",
        required=True,
        help="Base64-encoded 32-byte raw Ed25519 public key",
    )
    parser.add_argument(
        "--output",
        type=Path,
        required=True,
        help="Output path for nndesk-update-manifest.json",
    )
    parser.add_argument("--notes", default="", help="Optional release notes summary")
    parser.add_argument(
        "--notes-file",
        type=Path,
        default=None,
        help="Optional UTF-8 file containing release notes summary (mutually exclusive with --notes)",
    )
    parser.add_argument(
        "--paused",
        action="store_true",
        help="Mark this manifest as paused so clients do not auto-prompt updates",
    )
    parser.add_argument(
        "--require-installers",
        action="store_true",
        help="Also verify companion user installers (macOS DMG and Linux DEB) exist in --dist",
    )
    return parser.parse_args()


def resolve_notes(notes: str, notes_file: Path | None) -> str:
    """解析更新清单发布说明，避免命令行文本与文件参数同时传入产生歧义。

    设计原因：CI 生成的多行中文摘要通过 `--notes-file` 传入可规避 shell 转义问题，
    同时兼容手工调用直接传 `--notes`。
    """
    if notes and notes_file is not None:
        raise SystemExit("--notes and --notes-file cannot be used together")
    if notes_file is not None:
        if not notes_file.is_file():
            raise SystemExit(f"notes file does not exist: {notes_file}")
        return notes_file.read_text(encoding="utf-8").strip()
    return notes.strip()


def main() -> None:
    """脚本主入口：校验版本与标签、汇总四平台产物、签名自验并落盘。"""
    args = parse_args()

    if not VERSION_RE.fullmatch(args.version):
        raise SystemExit(f"invalid version format: {args.version!r}")
    if args.release_tag != f"v{args.version}":
        raise SystemExit(
            f"release tag ({args.release_tag!r}) must exactly match v{args.version}"
        )

    notes = resolve_notes(args.notes, args.notes_file)
    public_key = decode_public_key(args.public_key_base64)
    platforms = collect_platform_assets(
        args.dist,
        args.release_tag,
        verify_companion_installers=args.require_installers,
    )
    published_at = (
        datetime.now(timezone.utc)
        .replace(microsecond=0)
        .isoformat()
        .replace("+00:00", "Z")
    )

    payload: dict[str, object] = {
        "schema_version": SCHEMA_VERSION,
        "app": APP_ID,
        "version": args.version,
        "release_tag": args.release_tag,
        "published_at": published_at,
        "notes": notes,
        "paused": args.paused,
        "platforms": platforms,
    }

    envelope = sign_and_verify_envelope(payload, args.private_key, public_key)
    write_envelope(args.output, envelope)


if __name__ == "__main__":
    main()
