#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Validate Aden's repository-side execution program."""

from __future__ import annotations

import re
import sys
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
PACKETS = ROOT / "docs" / "roadmap" / "packets"
AUTHORITY_DOCUMENTS = {
    ROOT / "ISSUES.md": ("markdown", "historical-record", "docs/roadmap/index.adoc"),
    ROOT / "AUDIT_REMEDIATION_PLAN.md": (
        "markdown",
        "historical-remediation-record",
        "docs/roadmap/index.adoc",
    ),
    ROOT / "docs" / "roadmap" / "index.adoc": (
        "asciidoc",
        "executable-program",
        "none",
    ),
    ROOT / "docs" / "roadmap" / "execution-protocol.adoc": (
        "asciidoc",
        "execution-protocol",
        "none",
    ),
    ROOT / "docs" / "roadmap" / "scorecard.adoc": (
        "asciidoc",
        "milestone-scorecard",
        "none",
    ),
    ROOT / "docs" / "roadmap" / "authority.adoc": (
        "asciidoc",
        "authority-map",
        "none",
    ),
}
REQUIRED = {
    "packet-id",
    "status",
    "priority",
    "depends-on",
    "unlocks",
    "scope",
    "issue",
    "acceptance-version",
    "evidence-level",
}
REPOSITORY_STATES = {"proposed", "ready", "done", "invalidated", "abandoned"}
SATISFIES_DEPENDENCY = {"done"}
# Terminal repository states. A packet in one of these is finished work and must
# not be presented as something still to do.
TERMINAL_STATES = {"done", "invalidated", "abandoned"}
INDEX = ROOT / "docs" / "roadmap" / "index.adoc"
# Section headings that present packets as work still to be done. A terminal
# packet listed under one of these is program drift: the index is the program's
# statement of what remains, so it must not claim finished packets are live.
LIVE_HEADING = re.compile(
    r"\b(active|next|locked|ready|upcoming|planned|current)\b", re.IGNORECASE
)
# Section headings that present packets as finished work. The inverse drift (a
# live packet listed as completed) is caught by the same cross-check.
COMPLETED_HEADING = re.compile(
    r"\b(completed|done|landed|shipped|terminal|abandoned|invalidated|historical|closed)\b",
    re.IGNORECASE,
)
SECTION_HEADING = re.compile(r"^==\s+(.*?)\s*$")
XREF = re.compile(r"<<([a-z0-9-]+)(?:,[^>\n]+)?>>")
# Packet anchors look like ap-000, ap-101a, dx-101, oe-102. Used to flag a
# packet-shaped cross-reference that resolves to no packet (a typo) without
# flagging document anchors such as <<philosophy>> or <<program-scorecard>>.
PACKET_SHAPE = re.compile(r"^[a-z]{2}-\d{3}[a-z]?$")
ATTR = re.compile(r"^:([a-z0-9-]+):\s*(.*?)\s*$")
MARKDOWN_METADATA = re.compile(r"^<!--\s*([a-z0-9-]+):\s*(.*?)\s*-->\s*$")
AS_OF = re.compile(r"^\d{4}-\d{2}-\d{2}@[0-9a-f]{40}$")
ISSUE_URL = re.compile(r"^https://github\.com/[^/]+/[^/]+/issues/(\d+)$")
OPTIONAL_ISSUE = {"", "none", "optional"}
SECTIONS = (
    "Current evidence",
    "Outcome",
    "Scope",
    "Non-goals",
    "Acceptance",
    "Failure modes and rollback",
    "Completion evidence",
)


def comma_values(value: str) -> list[str]:
    if value.strip().lower() in {"", "none"}:
        return []
    return [item.strip() for item in value.split(",") if item.strip()]


def display_path(path: Path) -> str:
    try:
        return str(path.relative_to(ROOT))
    except ValueError:
        return str(path)


def metadata_from_text(text: str, syntax: str) -> dict[str, str]:
    pattern = ATTR if syntax == "asciidoc" else MARKDOWN_METADATA
    metadata: dict[str, str] = {}
    for line in text.splitlines():
        match = pattern.match(line)
        if match:
            metadata[match.group(1)] = match.group(2)
        elif line.strip():
            break
    return metadata


def validate_authority_metadata(
    documents: dict[Path, tuple[str, str, str]] | None = None,
) -> list[str]:
    """Require stable authority metadata on the program and archived records."""
    errors: list[str] = []
    for path, (syntax, expected_authority, expected_superseded_by) in (
        documents or AUTHORITY_DOCUMENTS
    ).items():
        if not path.is_file():
            errors.append(f"missing authority document: {display_path(path)}")
            continue
        metadata = metadata_from_text(path.read_text(encoding="utf-8"), syntax)
        for key in ("authority", "as-of", "superseded-by"):
            if not metadata.get(key):
                errors.append(f"{display_path(path)}: missing {key} metadata")
        if metadata.get("authority") != expected_authority:
            errors.append(
                f"{display_path(path)}: authority must be {expected_authority!r}"
            )
        if metadata.get("superseded-by") != expected_superseded_by:
            errors.append(
                f"{display_path(path)}: superseded-by must be {expected_superseded_by!r}"
            )
        if metadata.get("as-of") and not AS_OF.fullmatch(metadata["as-of"]):
            errors.append(
                f"{display_path(path)}: as-of must be YYYY-MM-DD@40-character-commit"
            )
    return errors


def load_packets() -> tuple[dict[str, dict[str, str]], list[str]]:
    found: dict[str, dict[str, str]] = {}
    errors: list[str] = []
    if not PACKETS.is_dir():
        return found, [f"missing packet directory: {PACKETS.relative_to(ROOT)}"]

    for path in sorted(PACKETS.glob("*.adoc")):
        attrs: dict[str, str] = {}
        text = path.read_text(encoding="utf-8")
        seen_attrs: set[str] = set()
        for line in text.splitlines():
            match = ATTR.match(line)
            if match:
                if match.group(1) in seen_attrs:
                    errors.append(
                        f"{display_path(path)}: duplicate attribute {match.group(1)}"
                    )
                seen_attrs.add(match.group(1))
                attrs[match.group(1)] = match.group(2)
            elif attrs and line.strip():
                break

        missing = sorted(REQUIRED - attrs.keys())
        if missing:
            errors.append(f"{display_path(path)}: missing {', '.join(missing)}")
            continue

        packet_id = attrs["packet-id"]
        if packet_id in found:
            errors.append(f"duplicate packet id {packet_id}: {path.relative_to(ROOT)}")
            continue
        if attrs["status"] not in REPOSITORY_STATES:
            errors.append(
                f"{packet_id}: invalid repository status {attrs['status']!r}"
            )
        if not re.fullmatch(r"P[0-3]", attrs["priority"]):
            errors.append(f"{packet_id}: priority must be P0..P3")
        if not re.fullmatch(r"E[0-4]", attrs["evidence-level"]):
            errors.append(f"{packet_id}: evidence-level must be E0..E4")
        if not attrs["acceptance-version"].isdigit():
            errors.append(f"{packet_id}: acceptance-version must be an integer")
        if attrs["issue"].strip().lower() not in OPTIONAL_ISSUE and not ISSUE_URL.fullmatch(attrs["issue"]):
            errors.append(f"{packet_id}: issue must be a GitHub issue URL or none")
        anchor = packet_id.lower().replace("-", "-")
        if f"[[{anchor}]]" not in text:
            errors.append(f"{packet_id}: missing stable anchor [[{anchor}]]")
        for heading in SECTIONS:
            if f"== {heading}" not in text:
                errors.append(f"{packet_id}: missing section '== {heading}'")
        attrs["_path"] = display_path(path)
        found[packet_id] = attrs
    return found, errors


def validate_graph(packets: dict[str, dict[str, str]]) -> list[str]:
    errors: list[str] = []
    issues: dict[str, str] = {}
    for packet_id, attrs in packets.items():
        issue = attrs["issue"].strip()
        if issue.lower() not in OPTIONAL_ISSUE:
            # A packet without a GitHub issue does not share a coordination
            # resource, so two such packets do not collide. Dependency and
            # unlock checks below still run for every packet.
            if issue in issues:
                errors.append(f"{packet_id}: shares issue with {issues[issue]}")
            else:
                issues[issue] = packet_id
        for dependency in comma_values(attrs["depends-on"]):
            if dependency not in packets:
                errors.append(f"{packet_id}: unknown dependency {dependency}")
        for unlocked in comma_values(attrs["unlocks"]):
            if unlocked not in packets:
                errors.append(f"{packet_id}: unknown unlock target {unlocked}")
            elif packet_id not in comma_values(packets[unlocked]["depends-on"]):
                errors.append(
                    f"{packet_id}: unlock target {unlocked} does not depend on {packet_id}"
                )

    visiting: set[str] = set()
    visited: set[str] = set()

    def visit(packet_id: str, trail: list[str]) -> None:
        if packet_id in visiting:
            cycle = trail[trail.index(packet_id) :] + [packet_id]
            errors.append("dependency cycle: " + " -> ".join(cycle))
            return
        if packet_id in visited:
            return
        visiting.add(packet_id)
        trail.append(packet_id)
        for dependency in comma_values(packets[packet_id]["depends-on"]):
            if dependency in packets:
                visit(dependency, trail)
        trail.pop()
        visiting.remove(packet_id)
        visited.add(packet_id)

    for packet_id in packets:
        visit(packet_id, [])

    for packet_id, attrs in packets.items():
        if attrs["status"] in {"ready", "done"}:
            unfinished = [
                dep
                for dep in comma_values(attrs["depends-on"])
                if dep in packets and packets[dep]["status"] not in SATISFIES_DEPENDENCY
            ]
            if unfinished:
                errors.append(
                    f"{packet_id}: {attrs['status']} with unfinished dependencies {', '.join(unfinished)}"
                )

    return errors


def validate_index_consistency(
    packets: dict[str, dict[str, str]], index_text: str
) -> list[str]:
    """Cross-check index.adoc against packet statuses.

    The index presents packets as active, next, locked, or completed work. The
    structural validator previously checked packet metadata and the dependency
    graph but never compared the index to the packets, so the index could list
    finished packets as live work (or live work as completed) without failing.
    This check closes that gap.

    Rules:

    * A terminal packet (done/invalidated/abandoned) listed under a live-work
      heading is drift; so is a non-terminal packet listed as completed work.
    * A packet-shaped cross-reference that resolves to no packet is a typo.
    * Every packet must be referenced somewhere in the index (no orphans).

    Document anchors such as <<philosophy>> or <<program-scorecard>> are not
    packet references and are left alone.
    """
    errors: list[str] = []
    packet_by_anchor = {packet_id.lower(): packet_id for packet_id in packets}
    referenced: set[str] = set()
    heading = ""
    for line in index_text.splitlines():
        section = SECTION_HEADING.match(line)
        if section:
            heading = section.group(1)
            continue
        for match in XREF.finditer(line):
            anchor = match.group(1)
            packet_id = packet_by_anchor.get(anchor)
            if packet_id is None:
                # Not a packet: either a document anchor (leave alone) or a
                # packet-shaped typo (flag it).
                if PACKET_SHAPE.match(anchor):
                    errors.append(
                        f"index.adoc: dangling packet reference <<{anchor}>>"
                    )
                continue
            referenced.add(anchor)
            status = packets[packet_id]["status"]
            live = bool(LIVE_HEADING.search(heading)) and not COMPLETED_HEADING.search(
                heading
            )
            completed = bool(COMPLETED_HEADING.search(heading))
            if live and status in TERMINAL_STATES:
                errors.append(
                    f"index.adoc: '{heading}' presents {packet_id} as live work, "
                    f"but its status is {status}"
                )
            elif completed and status not in TERMINAL_STATES:
                errors.append(
                    f"index.adoc: '{heading}' presents {packet_id} as completed "
                    f"work, but its status is {status}"
                )
    for packet_id in sorted(packets):
        if packet_id.lower() not in referenced:
            errors.append(f"index.adoc: packet {packet_id} is not referenced")
    return errors


def main() -> int:
    packets, errors = load_packets()
    errors.extend(validate_graph(packets))
    errors.extend(validate_authority_metadata())
    if INDEX.is_file():
        errors.extend(
            validate_index_consistency(packets, INDEX.read_text(encoding="utf-8"))
        )
    if errors:
        for error in errors:
            print(f"ERROR: {error}")
        print(f"roadmap validation failed: {len(errors)} error(s)")
        return 1
    print(
        f"roadmap validation passed: {len(packets)} packet(s), "
        "dependency graph acyclic, index consistent"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
