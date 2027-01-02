#!/usr/bin/env python3
"""Atomically sync and validate XERJ MCP registry and connector manifests.

Keeps version and integrity metadata synchronized across:
  - server.json                       (Official MCP Registry: io.github.xerj-org/xerj)
  - packaging/mcpb/manifest.json      (MCP Bundle spec 0.3)
  - .claude-plugin/marketplace.json   (Claude Code plugin marketplace)
  - glama.json                        (Glama directory maintainer manifest)
  - packaging/docker-mcp/Dockerfile   (optional: Docker MCP Catalog ARG XERJ_VERSION)

All inputs and schema rules (including the official MCP Registry 2025-12-11
server.schema.json constraints for io.github.xerj-org/xerj) are validated in
memory before any file is written. Writes are staged to sibling temporary files,
fsynced, and atomically swapped via os.replace() with rollback on failure.

Standard library only.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import sys
import tempfile
from pathlib import Path
from typing import Any
from urllib.parse import urlparse

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_REPO = "xerj-org/xerj"
MCP_SERVER_SCHEMA = "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json"
GLAMA_SCHEMA = "https://glama.ai/mcp/schemas/server.json"
EXPECTED_SERVER_NAME = "io.github.xerj-org/xerj"

SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
SEMVER_RE = re.compile(
    r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)"
    r"(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?"
    r"(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$"
)
SERVER_NAME_RE = re.compile(r"^[a-zA-Z0-9.-]+/[a-zA-Z0-9._-]+$")
GITHUB_USER_RE = re.compile(r"^[A-Za-z0-9](?:[A-Za-z0-9-]{0,37}[A-Za-z0-9])?$")
DOCKER_VER_RE = re.compile(r"^(ARG\s+XERJ_VERSION=)([^\s#]+)(.*)$", re.MULTILINE)

ALLOWED_REGISTRY_TYPES = {"mcpb", "npm", "pypi", "oci", "nuget"}
ALLOWED_TRANSPORTS = {"stdio", "streamable-http", "sse"}
VERSION_RANGE_TOKENS = ("^", "~", ">", "<", "*", ".x", ".X")


class ManifestError(ValueError):
    """Raised when input checksums or manifest schema validation fails."""


def normalize_version(tag_or_version: str) -> str:
    raw = tag_or_version.strip()
    version = raw[1:] if raw.startswith("v") else raw
    if not version or version.lower() == "latest":
        raise ManifestError(f"invalid release version {tag_or_version!r}")
    if any(tok in version for tok in VERSION_RANGE_TOKENS):
        raise ManifestError(f"version ranges are not allowed: {tag_or_version!r}")
    if not SEMVER_RE.match(version):
        raise ManifestError(f"version must be valid SemVer (got {tag_or_version!r})")
    return version


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def parse_sha256sums(text: str, source: str = "SHA256SUMS") -> dict[str, str]:
    """Parse `<64-hex>  <filename>` or `<64-hex> *<filename>` checksum files."""
    sums: dict[str, str] = {}
    for line_no, raw_line in enumerate(text.splitlines(), 1):
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split(None, 1)
        if len(parts) != 2:
            raise ManifestError(f"{source}:{line_no}: expected '<sha256> <filename>', got {raw_line!r}")
        digest = parts[0].strip().lower()
        name = parts[1].strip()
        if name.startswith("*"):
            name = name[1:]
        if not name:
            raise ManifestError(f"{source}:{line_no}: missing filename")
        if not SHA256_RE.match(digest):
            raise ManifestError(f"{source}:{line_no}: malformed SHA-256 digest {parts[0]!r}")
        if name in sums and sums[name] != digest:
            raise ManifestError(
                f"{source}:{line_no}: conflicting SHA-256 for {name!r}: {sums[name]} vs {digest}"
            )
        sums[name] = digest
    return sums


def load_sha256sums(path: Path | None) -> dict[str, str]:
    if path is None:
        return {}
    if not path.is_file():
        raise ManifestError(f"--sha256sums file not found: {path}")
    return parse_sha256sums(path.read_text(encoding="utf-8"), str(path))


def _is_https_url(value: Any) -> bool:
    if not isinstance(value, str) or not value:
        return False
    parsed = urlparse(value)
    return parsed.scheme == "https" and bool(parsed.netloc)


def _check_non_empty_str(obj: dict[str, Any], key: str, where: str, errors: list[str],
                         min_len: int = 1, max_len: int | None = None) -> str | None:
    val = obj.get(key)
    if not isinstance(val, str):
        errors.append(f"{where}: `{key}` must be a string")
        return None
    if len(val) < min_len:
        errors.append(f"{where}: `{key}` must be at least {min_len} character(s)")
    if max_len is not None and len(val) > max_len:
        errors.append(f"{where}: `{key}` exceeds maxLength {max_len} (got {len(val)})")
    return val


def validate_server_json(
    doc: Any,
    expected_name: str | None = EXPECTED_SERVER_NAME,
) -> list[str]:
    """Validate server.json against official MCP Registry 2025-12-11 schema."""
    errors: list[str] = []
    where = "server.json"
    if not isinstance(doc, dict):
        return [f"{where}: root must be a JSON object"]

    schema = doc.get("$schema")
    if schema != MCP_SERVER_SCHEMA:
        errors.append(f"{where}: `$schema` must be {MCP_SERVER_SCHEMA!r}, got {schema!r}")

    name = _check_non_empty_str(doc, "name", where, errors, min_len=3, max_len=200)
    if name is not None:
        if not SERVER_NAME_RE.match(name) or name.count("/") != 1:
            errors.append(f"{where}: `name` {name!r} is not valid reverse-DNS 'namespace/server'")
        elif expected_name is not None and name != expected_name:
            errors.append(f"{where}: `name` must be {expected_name!r}, got {name!r}")

    _check_non_empty_str(doc, "description", where, errors, min_len=1, max_len=100)
    if "title" in doc:
        _check_non_empty_str(doc, "title", where, errors, min_len=1, max_len=100)

    version = _check_non_empty_str(doc, "version", where, errors, min_len=1, max_len=255)
    if version is not None:
        try:
            normalize_version(version)
        except ManifestError as exc:
            errors.append(f"{where}: invalid `version`: {exc}")

    if "websiteUrl" in doc and not _is_https_url(doc["websiteUrl"]):
        errors.append(f"{where}: `websiteUrl` must be an https:// URI")

    if "repository" in doc:
        repo = doc["repository"]
        if not isinstance(repo, dict):
            errors.append(f"{where}: `repository` must be an object")
        else:
            if not _is_https_url(repo.get("url")):
                errors.append(f"{where}: `repository.url` must be an https:// URI")
            _check_non_empty_str(repo, "source", f"{where}.repository", errors)

    packages = doc.get("packages")
    if not isinstance(packages, list) or not packages:
        errors.append(f"{where}: `packages` must be a non-empty array")
        return errors

    mcpb_count = 0
    for idx, pkg in enumerate(packages):
        pwhere = f"{where}.packages[{idx}]"
        if not isinstance(pkg, dict):
            errors.append(f"{pwhere}: package entry must be an object")
            continue
        reg_type = pkg.get("registryType")
        if reg_type not in ALLOWED_REGISTRY_TYPES:
            errors.append(f"{pwhere}: `registryType` {reg_type!r} not in {sorted(ALLOWED_REGISTRY_TYPES)}")
        identifier = _check_non_empty_str(pkg, "identifier", pwhere, errors)

        transport = pkg.get("transport")
        if not isinstance(transport, dict) or transport.get("type") not in ALLOWED_TRANSPORTS:
            errors.append(f"{pwhere}: `transport.type` must be one of {sorted(ALLOWED_TRANSPORTS)}")

        if "version" in pkg:
            pkg_ver = _check_non_empty_str(pkg, "version", pwhere, errors)
            if pkg_ver is not None:
                try:
                    normalize_version(pkg_ver)
                except ManifestError as exc:
                    errors.append(f"{pwhere}: invalid `version`: {exc}")
                if version is not None and pkg_ver != version:
                    errors.append(
                        f"{pwhere}: package `version` {pkg_ver!r} does not match server `version` {version!r}"
                    )

        if reg_type == "mcpb":
            mcpb_count += 1
            if identifier is not None:
                if not _is_https_url(identifier):
                    errors.append(f"{pwhere}: mcpb `identifier` must be an https:// URL")
                elif "mcp" not in identifier.lower() or not identifier.endswith(".mcpb"):
                    errors.append(
                        f"{pwhere}: mcpb `identifier` must contain 'mcp' and end with '.mcpb': {identifier!r}"
                    )
            digest = pkg.get("fileSha256")
            if not isinstance(digest, str) or not SHA256_RE.match(digest):
                errors.append(f"{pwhere}: mcpb `fileSha256` must be a 64-character lowercase hex SHA-256")
            if "version" not in pkg:
                errors.append(f"{pwhere}: mcpb package should declare `version`")

        env_vars = pkg.get("environmentVariables")
        if env_vars is not None:
            if not isinstance(env_vars, list):
                errors.append(f"{pwhere}: `environmentVariables` must be an array")
            else:
                for eidx, ev in enumerate(env_vars):
                    ewhere = f"{pwhere}.environmentVariables[{eidx}]"
                    if not isinstance(ev, dict):
                        errors.append(f"{ewhere}: must be an object")
                        continue
                    _check_non_empty_str(ev, "name", ewhere, errors)
                    if "isRequired" in ev and not isinstance(ev["isRequired"], bool):
                        errors.append(f"{ewhere}: `isRequired` must be boolean")
                    if "isSecret" in ev and not isinstance(ev["isSecret"], bool):
                        errors.append(f"{ewhere}: `isSecret` must be boolean")

    if mcpb_count == 0:
        errors.append(f"{where}: expected at least one `mcpb` package entry")
    return errors


def validate_mcpb_manifest(doc: Any) -> list[str]:
    """Validate packaging/mcpb/manifest.json (MCPB spec 0.3)."""
    errors: list[str] = []
    where = "packaging/mcpb/manifest.json"
    if not isinstance(doc, dict):
        return [f"{where}: root must be a JSON object"]

    if doc.get("manifest_version") != "0.3":
        errors.append(f"{where}: `manifest_version` must be '0.3', got {doc.get('manifest_version')!r}")
    _check_non_empty_str(doc, "name", where, errors)
    _check_non_empty_str(doc, "display_name", where, errors)
    _check_non_empty_str(doc, "description", where, errors)

    version = _check_non_empty_str(doc, "version", where, errors)
    if version is not None:
        try:
            normalize_version(version)
        except ManifestError as exc:
            errors.append(f"{where}: invalid `version`: {exc}")

    server = doc.get("server")
    if not isinstance(server, dict):
        errors.append(f"{where}: `server` must be an object")
    else:
        if server.get("type") != "binary":
            errors.append(f"{where}: `server.type` must be 'binary'")
        _check_non_empty_str(server, "entry_point", f"{where}.server", errors)
        if not isinstance(server.get("mcp_config"), dict):
            errors.append(f"{where}: `server.mcp_config` must be an object")

    compat = doc.get("compatibility")
    if not isinstance(compat, dict) or not isinstance(compat.get("platforms"), list) or not compat["platforms"]:
        errors.append(f"{where}: `compatibility.platforms` must be a non-empty list")

    return errors


def validate_marketplace_json(doc: Any) -> list[str]:
    """Validate .claude-plugin/marketplace.json."""
    errors: list[str] = []
    where = ".claude-plugin/marketplace.json"
    if not isinstance(doc, dict):
        return [f"{where}: root must be a JSON object"]

    _check_non_empty_str(doc, "name", where, errors)
    _check_non_empty_str(doc, "description", where, errors)

    owner = doc.get("owner")
    if not isinstance(owner, dict):
        errors.append(f"{where}: `owner` must be an object")
    else:
        _check_non_empty_str(owner, "name", f"{where}.owner", errors)

    meta = doc.get("metadata")
    meta_ver: str | None = None
    if meta is not None:
        if not isinstance(meta, dict):
            errors.append(f"{where}: `metadata` must be an object")
        elif "version" in meta:
            meta_ver = _check_non_empty_str(meta, "version", f"{where}.metadata", errors)
            if meta_ver is not None:
                try:
                    normalize_version(meta_ver)
                except ManifestError as exc:
                    errors.append(f"{where}.metadata: invalid `version`: {exc}")

    plugins = doc.get("plugins")
    if not isinstance(plugins, list) or not plugins:
        errors.append(f"{where}: `plugins` must be a non-empty array")
        return errors

    for idx, plugin in enumerate(plugins):
        pwhere = f"{where}.plugins[{idx}]"
        if not isinstance(plugin, dict):
            errors.append(f"{pwhere}: plugin entry must be an object")
            continue
        _check_non_empty_str(plugin, "name", pwhere, errors)
        _check_non_empty_str(plugin, "source", pwhere, errors)
        _check_non_empty_str(plugin, "description", pwhere, errors)
        pver = _check_non_empty_str(plugin, "version", pwhere, errors)
        if pver is not None:
            try:
                normalize_version(pver)
            except ManifestError as exc:
                errors.append(f"{pwhere}: invalid `version`: {exc}")
            if meta_ver is not None and pver != meta_ver:
                errors.append(
                    f"{pwhere}: plugin `version` {pver!r} does not match `metadata.version` {meta_ver!r}"
                )

    return errors


def validate_glama_json(doc: Any) -> list[str]:
    """Validate glama.json against https://glama.ai/mcp/schemas/server.json."""
    errors: list[str] = []
    where = "glama.json"
    if not isinstance(doc, dict):
        return [f"{where}: root must be a JSON object"]

    allowed_keys = {"$schema", "maintainers"}
    extra = sorted(set(doc.keys()) - allowed_keys)
    if extra:
        errors.append(f"{where}: unexpected top-level key(s) for Glama schema: {extra}")

    if doc.get("$schema") != GLAMA_SCHEMA:
        errors.append(f"{where}: `$schema` must be {GLAMA_SCHEMA!r}, got {doc.get('$schema')!r}")

    maintainers = doc.get("maintainers")
    if not isinstance(maintainers, list) or not maintainers:
        errors.append(f"{where}: `maintainers` must be a non-empty array")
        return errors

    seen: set[str] = set()
    for idx, item in enumerate(maintainers):
        if not isinstance(item, str) or not GITHUB_USER_RE.match(item):
            errors.append(f"{where}.maintainers[{idx}]: invalid GitHub username {item!r}")
        elif item in seen:
            errors.append(f"{where}.maintainers[{idx}]: duplicate maintainer {item!r}")
        else:
            seen.add(item)
    return errors


def _format_json(doc: dict[str, Any]) -> bytes:
    return (json.dumps(doc, indent=2, ensure_ascii=False) + "\n").encode("utf-8")


def _write_staged(fd: int, payload: bytes, mode: int | None) -> None:
    with os.fdopen(fd, "wb") as fh:
        fh.write(payload)
        fh.flush()
        # mkstemp defaults to owner-only access, even when replacing a shared file.
        if mode is not None:
            os.fchmod(fh.fileno(), mode)
        os.fsync(fh.fileno())


def _atomic_write_batch(updates: list[tuple[Path, bytes]]) -> None:
    """Atomically write all files in `updates`, rolling back on any failure."""
    originals: dict[Path, bytes | None] = {}
    modes: dict[Path, int] = {}
    staged: list[tuple[Path, Path]] = []
    replaced: list[Path] = []
    try:
        for target, payload in updates:
            try:
                with target.open("rb") as original:
                    originals[target] = original.read()
                    if os.name == "posix":
                        modes[target] = os.fstat(original.fileno()).st_mode & 0o777
            except FileNotFoundError:
                originals[target] = None
            target.parent.mkdir(parents=True, exist_ok=True)
            fd, tmp_name = tempfile.mkstemp(
                prefix=f".{target.name}.",
                suffix=".tmp",
                dir=str(target.parent),
            )
            tmp_path = Path(tmp_name)
            staged.append((tmp_path, target))
            _write_staged(fd, payload, modes.get(target))

        for tmp_path, target in staged:
            os.replace(tmp_path, target)
            replaced.append(target)
    except BaseException:
        # Clean up any unswapped temp files
        for tmp_path, _ in staged:
            tmp_path.unlink(missing_ok=True)
        # Roll back files already replaced
        for target in reversed(replaced):
            orig = originals.get(target)
            try:
                if orig is None:
                    target.unlink(missing_ok=True)
                else:
                    fd, rb_name = tempfile.mkstemp(
                        prefix=f".{target.name}.rb.",
                        dir=str(target.parent),
                    )
                    try:
                        _write_staged(fd, orig, modes.get(target))
                        os.replace(rb_name, target)
                    except BaseException:
                        Path(rb_name).unlink(missing_ok=True)
                        raise
            except OSError:
                pass
        raise


def resolve_mcpb_sha256(
    version: str,
    sums: dict[str, str],
    mcpb_sha256: str | None = None,
    mcpb_file: Path | None = None,
) -> str:
    bundle_name = f"xerj-mcp-{version}.mcpb"
    candidates: list[tuple[str, str]] = []

    if mcpb_file is not None:
        if not mcpb_file.is_file():
            raise ManifestError(f"--mcpb-file does not exist: {mcpb_file}")
        candidates.append((f"--mcpb-file ({mcpb_file.name})", sha256_file(mcpb_file)))

    if mcpb_sha256 is not None:
        clean = mcpb_sha256.strip().lower()
        if not SHA256_RE.match(clean):
            raise ManifestError(f"--mcpb-sha256 must be 64 hex chars, got {mcpb_sha256!r}")
        candidates.append(("--mcpb-sha256", clean))

    if bundle_name in sums:
        candidates.append((f"SHA256SUMS ({bundle_name})", sums[bundle_name]))

    if not candidates:
        raise ManifestError(
            f"missing SHA-256 for {bundle_name}: supply --mcpb-file, --mcpb-sha256, "
            f"or include {bundle_name} in --sha256sums"
        )

    first_src, digest = candidates[0]
    for src, other in candidates[1:]:
        if other != digest:
            raise ManifestError(
                f"SHA-256 mismatch for {bundle_name}: {first_src} has {digest}, "
                f"but {src} has {other}"
            )
    return digest


def _manifest_paths(root: Path) -> dict[str, Path]:
    return {
        "server": root / "server.json",
        "mcpb": root / "packaging" / "mcpb" / "manifest.json",
        "marketplace": root / ".claude-plugin" / "marketplace.json",
        "glama": root / "glama.json",
        "dockerfile": root / "packaging" / "docker-mcp" / "Dockerfile",
    }


def load_manifests(root: Path) -> tuple[dict[str, Path], dict[str, Any]]:
    paths = _manifest_paths(root)
    docs: dict[str, Any] = {}
    for key in ("server", "mcpb", "marketplace", "glama"):
        p = paths[key]
        if not p.is_file():
            raise ManifestError(f"missing required manifest: {p}")
        try:
            docs[key] = json.loads(p.read_text(encoding="utf-8"))
        except json.JSONDecodeError as exc:
            raise ManifestError(f"{p}: invalid JSON: {exc}") from exc
    return paths, docs


def validate_all(
    docs: dict[str, Any],
    expected_version: str | None = None,
    expected_mcpb_sha256: str | None = None,
) -> list[str]:
    errors: list[str] = []
    errors.extend(validate_server_json(docs["server"]))
    errors.extend(validate_mcpb_manifest(docs["mcpb"]))
    errors.extend(validate_marketplace_json(docs["marketplace"]))
    errors.extend(validate_glama_json(docs["glama"]))

    server_ver = docs["server"].get("version")
    mcpb_ver = docs["mcpb"].get("version")
    market_meta_ver = (docs["marketplace"].get("metadata") or {}).get("version")
    plugin_vers = [
        p.get("version")
        for p in docs["marketplace"].get("plugins", [])
        if isinstance(p, dict)
    ]

    if server_ver != mcpb_ver:
        errors.append(
            f"version drift: server.json has {server_ver!r} vs packaging/mcpb/manifest.json {mcpb_ver!r}"
        )
    if market_meta_ver != server_ver:
        errors.append(
            f"version drift: .claude-plugin/marketplace.json metadata.version has {market_meta_ver!r} "
            f"vs server.json {server_ver!r}"
        )
    for idx, pver in enumerate(plugin_vers):
        if pver != server_ver:
            errors.append(
                f"version drift: .claude-plugin/marketplace.json plugins[{idx}].version has {pver!r} "
                f"vs server.json {server_ver!r}"
            )

    if expected_version is not None and server_ver != expected_version:
        errors.append(f"expected version {expected_version!r}, found {server_ver!r}")

    if expected_mcpb_sha256 is not None:
        mcpb_pkgs = [
            p for p in docs["server"].get("packages", [])
            if isinstance(p, dict) and p.get("registryType") == "mcpb"
        ]
        if not mcpb_pkgs or mcpb_pkgs[0].get("fileSha256") != expected_mcpb_sha256:
            got = mcpb_pkgs[0].get("fileSha256") if mcpb_pkgs else None
            errors.append(
                f"server.json mcpb fileSha256 mismatch: expected {expected_mcpb_sha256!r}, got {got!r}"
            )
    return errors


def sync_manifests(
    root: Path,
    tag: str,
    sha256sums_path: Path | None = None,
    mcpb_sha256: str | None = None,
    mcpb_file: Path | None = None,
    upload_tag: str | None = None,
    repo: str = DEFAULT_REPO,
    dry_run: bool = False,
    sync_dockerfile: bool = True,
) -> dict[str, Any]:
    version = normalize_version(tag)
    resolved_upload_tag = upload_tag or f"mcpb-v{version}"
    sums = load_sha256sums(sha256sums_path)

    digest = resolve_mcpb_sha256(
        version=version,
        sums=sums,
        mcpb_sha256=mcpb_sha256,
        mcpb_file=mcpb_file,
    )

    paths, docs = load_manifests(root)

    # 1. server.json
    server_doc = docs["server"]
    server_doc["version"] = version
    mcpb_url = f"https://github.com/{repo}/releases/download/{resolved_upload_tag}/xerj-mcp-{version}.mcpb"
    mcpb_updated = False
    for pkg in server_doc.get("packages", []):
        if not isinstance(pkg, dict):
            continue
        if pkg.get("registryType") == "mcpb":
            pkg["identifier"] = mcpb_url
            pkg["fileSha256"] = digest
            pkg["version"] = version
            mcpb_updated = True
        elif "version" in pkg:
            pkg["version"] = version
    if not mcpb_updated:
        raise ManifestError(f"{paths['server']}: no mcpb package entry found")

    # 2. packaging/mcpb/manifest.json
    docs["mcpb"]["version"] = version

    # 3. .claude-plugin/marketplace.json
    marketplace_doc = docs["marketplace"]
    meta = marketplace_doc.get("metadata")
    if not isinstance(meta, dict):
        meta = {}
        marketplace_doc["metadata"] = meta
    meta["version"] = version
    for plugin in marketplace_doc.get("plugins", []):
        if isinstance(plugin, dict):
            plugin["version"] = version

    # 4. glama.json (validated strictly, preserved without invalid keys)
    errors = validate_all(docs, expected_version=version, expected_mcpb_sha256=digest)
    if errors:
        raise ManifestError("manifest validation failed:\n  - " + "\n  - ".join(errors))

    updates: list[tuple[Path, bytes]] = [
        (paths["server"], _format_json(docs["server"])),
        (paths["mcpb"], _format_json(docs["mcpb"])),
        (paths["marketplace"], _format_json(docs["marketplace"])),
        (paths["glama"], _format_json(docs["glama"])),
    ]

    if sync_dockerfile and paths["dockerfile"].is_file():
        orig_df = paths["dockerfile"].read_text(encoding="utf-8")
        new_df, count = DOCKER_VER_RE.subn(rf"\g<1>{version}\g<3>", orig_df, count=1)
        if count == 1 and new_df != orig_df:
            updates.append((paths["dockerfile"], new_df.encode("utf-8")))

    if not dry_run:
        _atomic_write_batch(updates)

    return {
        "version": version,
        "upload_tag": resolved_upload_tag,
        "mcpb_url": mcpb_url,
        "mcpb_sha256": digest,
        "updated_files": [str(p.relative_to(root)) for p, _ in updates],
    }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(
        description="Atomically sync and validate XERJ MCP registry manifests.",
    )
    ap.add_argument("--tag", help="Release tag or version (e.g. v1.0.0-rc.107)")
    ap.add_argument("--sha256sums", type=Path, help="Path to release SHA256SUMS file")
    ap.add_argument("--mcpb-sha256", help="Explicit 64-hex SHA-256 digest of xerj-mcp-<version>.mcpb")
    ap.add_argument("--mcpb-file", type=Path, help="Path to built xerj-mcp-<version>.mcpb bundle")
    ap.add_argument("--upload-tag", help="Release tag hosting the .mcpb asset (default: mcpb-v<version>)")
    ap.add_argument("--repo", default=DEFAULT_REPO, help=f"GitHub repo slug (default: {DEFAULT_REPO})")
    ap.add_argument("--root", type=Path, default=ROOT, help="Repository root directory")
    ap.add_argument("--check", action="store_true", help="Validate manifests without modifying files")
    ap.add_argument("--dry-run", action="store_true", help="Validate and compute updates without writing")
    ap.add_argument("--no-dockerfile", action="store_true", help="Do not update packaging/docker-mcp/Dockerfile")
    args = ap.parse_args(argv)

    try:
        if args.check:
            _, docs = load_manifests(args.root)
            expected_version = normalize_version(args.tag) if args.tag else None
            expected_digest: str | None = None
            sums = load_sha256sums(args.sha256sums)
            ver = expected_version or str(docs["server"].get("version", ""))
            if args.mcpb_file or args.mcpb_sha256 or f"xerj-mcp-{ver}.mcpb" in sums:
                expected_digest = resolve_mcpb_sha256(
                    version=ver,
                    sums=sums,
                    mcpb_sha256=args.mcpb_sha256,
                    mcpb_file=args.mcpb_file,
                )
            errors = validate_all(
                docs,
                expected_version=expected_version,
                expected_mcpb_sha256=expected_digest,
            )
            if errors:
                for err in errors:
                    print(f"error: {err}", file=sys.stderr)
                return 1
            print(
                f"ok: manifests valid and synchronized at version {docs['server']['version']} "
                f"({docs['server']['name']})"
            )
            return 0

        if not args.tag:
            ap.error("--tag is required unless --check is set")

        result = sync_manifests(
            root=args.root,
            tag=args.tag,
            sha256sums_path=args.sha256sums,
            mcpb_sha256=args.mcpb_sha256,
            mcpb_file=args.mcpb_file,
            upload_tag=args.upload_tag,
            repo=args.repo,
            dry_run=args.dry_run,
            sync_dockerfile=not args.no_dockerfile,
        )
        verb = "dry-run" if args.dry_run else "synced"
        print(f"{verb} version={result['version']} mcpb_sha256={result['mcpb_sha256']}")
        for rel in result["updated_files"]:
            print(f"  {rel}")
        return 0
    except ManifestError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
