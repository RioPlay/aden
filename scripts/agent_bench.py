#!/usr/bin/env python3
# Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Paired end-to-end agent benchmark for conventional and Aden navigation.

The benchmark runs the same repository question through two read-only agent
conditions and scores the final answer against deterministic fact/evidence
patterns. Codex has a native adapter; any other provider can use the external
command contract. A fixture engine keeps the harness cheap and deterministic.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any


ROOT = Path(__file__).resolve().parents[1]
DEFAULT_TASKS = ROOT / "scripts" / "agent-bench" / "tasks.json"
CONDITIONS = ("baseline", "aden")
LEGACY_PROTOCOL = "legacy-retrieval-v1"
NEUTRAL_PROTOCOL = "agent-usage-v1"
PROTOCOLS = (LEGACY_PROTOCOL, NEUTRAL_PROTOCOL)
REPORT_SCHEMA_VERSION = 2
ANSWER_SCHEMA_ID = "answer-evidence-v1"
ADEN_EXPECTED_CATEGORIES = {
    "architecture",
    "concept_discovery",
    "dependency_trace",
    "symbol_explanation",
}

ANSWER_SCHEMA = {
    "$schema": "https://json-schema.org/draft/2020-12/schema",
    "type": "object",
    "additionalProperties": False,
    "required": ["answer", "evidence"],
    "properties": {
        "answer": {"type": "string"},
        "evidence": {
            "type": "array",
            "items": {
                "type": "object",
                "additionalProperties": False,
                "required": ["path", "line", "anchor"],
                "properties": {
                    "path": {"type": "string"},
                    "line": {"type": ["integer", "null"]},
                    "anchor": {"type": ["string", "null"]},
                },
            },
        },
    },
}


def load_tasks(path: Path) -> dict[str, Any]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if data.get("schema_version") != 1:
        raise ValueError("task corpus schema_version must be 1")
    repos = data.get("repositories")
    tasks = data.get("tasks")
    if not isinstance(repos, dict) or not isinstance(tasks, list) or not tasks:
        raise ValueError("task corpus requires repositories and a non-empty tasks list")
    seen: set[str] = set()
    for task in tasks:
        task_id = task.get("id")
        if not isinstance(task_id, str) or not task_id or task_id in seen:
            raise ValueError(f"invalid or duplicate task id: {task_id!r}")
        seen.add(task_id)
        if task.get("repository") not in repos:
            raise ValueError(f"{task_id}: unknown repository {task.get('repository')!r}")
        if not task.get("question") or not task.get("required_facts"):
            raise ValueError(f"{task_id}: question and required_facts are required")
        for fact in task["required_facts"]:
            if not fact.get("id") or not fact.get("any_of"):
                raise ValueError(f"{task_id}: every fact needs id and any_of")
            compile_patterns(fact["any_of"], f"{task_id}:{fact['id']}")
        for evidence in task.get("expected_evidence", []):
            compile_patterns(evidence.get("any_of", []), f"{task_id}:evidence")
        compile_patterns(task.get("forbidden_claims", []), f"{task_id}:forbidden")
    return data


def compile_patterns(patterns: list[str], label: str) -> list[re.Pattern[str]]:
    try:
        return [re.compile(pattern, re.IGNORECASE | re.MULTILINE) for pattern in patterns]
    except re.error as error:
        raise ValueError(f"{label}: invalid regex: {error}") from error


def resolve_repo(repo: dict[str, Any]) -> Path:
    env_key = repo.get("path_env")
    raw = os.environ.get(env_key, "") if env_key else ""
    raw = raw or repo.get("default_path", "")
    return Path(os.path.expandvars(os.path.expanduser(raw))).resolve()


def git_revision(path: Path) -> str | None:
    result = subprocess.run(
        ["git", "-C", str(path), "rev-parse", "HEAD"],
        capture_output=True,
        text=True,
    )
    return result.stdout.strip() if result.returncode == 0 else None


def sha256_bytes(value: bytes) -> str:
    return hashlib.sha256(value).hexdigest()


def file_identity(path: Path) -> dict[str, Any]:
    try:
        content = path.read_bytes()
        return {"path": str(path.resolve()), "sha256": sha256_bytes(content), "bytes": len(content)}
    except OSError as error:
        return {"path": str(path), "sha256": None, "error": str(error)}


def binary_identity(command: str) -> dict[str, Any]:
    resolved = shutil.which(command)
    if resolved is None and Path(command).is_file():
        resolved = str(Path(command).resolve())
    return {"requested": command, **(file_identity(Path(resolved)) if resolved else {
        "path": None, "sha256": None, "error": "executable not found",
    })}


def aden_binary() -> str:
    # Keep the legacy prompt's binary resolution unchanged.
    default_aden = ROOT / "target" / "release" / "aden"
    return os.environ.get("ADEN_BENCH_BIN", str(default_aden) if default_aden.is_file() else "aden")


def repository_identity(path: Path) -> dict[str, Any]:
    """Retain the actual tracked patch and hash untracked inputs without changing Git state."""
    identity: dict[str, Any] = {"path": str(path), "revision": git_revision(path)}
    commands = {
        "status": ["status", "--porcelain=v1", "--untracked-files=all"],
        "dirty_diff": ["diff", "--no-ext-diff", "--binary", "HEAD", "--"],
        "untracked": ["ls-files", "--others", "--exclude-standard", "-z"],
    }
    results = {
        key: subprocess.run(["git", "-C", str(path), *command], capture_output=True)
        for key, command in commands.items()
    }
    errors = {key: result.stderr.decode("utf-8", errors="replace") for key, result in results.items()
              if result.returncode != 0}
    status = results["status"].stdout.decode("utf-8", errors="replace")
    patch = results["dirty_diff"].stdout
    identity.update({
        "dirty": bool(status) if not errors else None,
        "status": status,
        "dirty_diff": patch.decode("utf-8", errors="replace"),
        "dirty_diff_sha256": sha256_bytes(patch) if not errors else None,
        "untracked_files": [file_identity(path / os.fsdecode(name))
                            for name in results["untracked"].stdout.split(b"\0") if name],
    })
    if errors:
        identity["errors"] = errors
    return identity


def repository_fingerprint(identity: dict[str, Any]) -> dict[str, Any]:
    """Return the fields that must remain stable across a benchmark arm."""
    return {
        "revision": identity.get("revision"),
        "status": identity.get("status"),
        "dirty_diff_sha256": identity.get("dirty_diff_sha256"),
        "untracked_files": [
            {"path": item.get("path"), "sha256": item.get("sha256"), "bytes": item.get("bytes")}
            for item in identity.get("untracked_files", [])
        ],
        "errors": identity.get("errors"),
    }


def run_identity(args: argparse.Namespace) -> dict[str, Any]:
    binaries = {"aden": binary_identity(aden_binary())}
    if args.engine == "codex":
        binaries["agent"] = binary_identity(args.codex_bin)
    elif args.engine == "command":
        argv = shlex.split(args.agent_command)
        binaries["agent"] = binary_identity(argv[0]) if argv else None
        binaries["adapter_files"] = [file_identity(Path(arg)) for arg in argv[1:] if Path(arg).is_file()]
    schema_text = json.dumps(ANSWER_SCHEMA, sort_keys=True, separators=(",", ":"))
    return {
        "protocol": args.protocol,
        "transport": getattr(args, "transport", "cli"),
        "answer_schema": {"id": ANSWER_SCHEMA_ID, "sha256": sha256_bytes(schema_text.encode()),
                          "definition": ANSWER_SCHEMA},
        "model_settings": {"requested_model": args.model, "overrides": args.model_setting,
                           "effective_model": None, "effective_settings": None},
        "runner_settings": {"timeout_seconds": args.timeout, "requested_sandbox": args.sandbox,
                            "requested_approval_policy": "never",
                            "sandbox_enforcement": "codex" if args.engine == "codex" else
                                                   "external-adapter" if args.engine == "command" else "no-agent",
                            "agent_command": args.agent_command if args.engine == "command" else None},
        "binaries": binaries,
        "harness": file_identity(Path(__file__)),
        "corpus_identity": file_identity(args.tasks),
    }


def score_response(task: dict[str, Any], response: dict[str, Any]) -> dict[str, Any]:
    answer = response.get("answer", "")
    evidence = response.get("evidence", [])
    evidence_text = "\n".join(
        " ".join(str(value or "") for value in (item.get("path"), item.get("anchor")))
        for item in evidence
        if isinstance(item, dict)
    )

    facts = []
    for fact in task["required_facts"]:
        matched = any(pattern.search(answer) for pattern in compile_patterns(fact["any_of"], fact["id"]))
        facts.append({"id": fact["id"], "matched": matched})

    evidence_scores = []
    for index, expected in enumerate(task.get("expected_evidence", []), start=1):
        matched = any(
            pattern.search(evidence_text)
            for pattern in compile_patterns(expected["any_of"], f"evidence-{index}")
        )
        evidence_scores.append({"id": expected.get("id", str(index)), "matched": matched})

    forbidden = [
        pattern.pattern
        for pattern in compile_patterns(task.get("forbidden_claims", []), "forbidden")
        if pattern.search(answer)
    ]
    fact_recall = sum(item["matched"] for item in facts) / len(facts)
    evidence_recall = (
        sum(item["matched"] for item in evidence_scores) / len(evidence_scores)
        if evidence_scores
        else 1.0
    )
    return {
        "fact_recall": round(fact_recall, 4),
        "evidence_recall": round(evidence_recall, 4),
        "forbidden_claims": forbidden,
        "grounded_complete": fact_recall == 1.0 and evidence_recall == 1.0 and not forbidden,
        "facts": facts,
        "evidence": evidence_scores,
    }


def prompt_for(task: dict[str, Any], condition: str, protocol: str = LEGACY_PROTOCOL,
               transport: str = "cli") -> str:
    if protocol not in PROTOCOLS:
        raise ValueError(f"unknown protocol: {protocol}")
    if transport not in {"cli", "mcp"} or (transport == "mcp" and protocol != NEUTRAL_PROTOCOL):
        raise ValueError("MCP transport requires agent-usage-v1; transport must be cli or mcp")
    shared = f"""Answer this repository question using read-only investigation.

Question: {task['question']}

Return only the JSON object required by the provided output schema. Keep the answer concise but
complete. Evidence must cite repository-relative paths, line numbers when available, and Aden
anchors when used. Do not modify files, run tests, install dependencies, or access the network.
"""
    if condition == "baseline":
        return shared + """
Condition: conventional navigation. Do not invoke `aden` or any Aden MCP tool. Use normal
repository discovery such as `rg`, file reads, and read-only Git commands.
"""
    if protocol == NEUTRAL_PROTOCOL:
        target = f"\nSupplied target (may require disambiguation): {task['aden_from']}\n" if task.get("aden_from") else ""
        transport_guidance = (
            "Use the configured isolated Aden MCP tools for the assigned repository. The adapter\n"
            "must isolate that server from other repositories and user MCP configuration."
            if transport == "mcp" else
            f"The available Aden executable is {aden_binary()!r}. CLI calls must use an explicit `--project .`\n"
            "argument. Do not call Aden MCP tools: this harness isolates each task from user MCP configuration."
        )
        return shared + f"""
Protocol: {NEUTRAL_PROTOCOL}.
Condition: Aden-assisted repository investigation. Choose tools and their order according to the
question and the evidence you receive. Direct navigation to known symbols is permitted. Use Aden
for structure-aware navigation; exact source reads and read-only Git inspection are permitted to
verify claims. Inspect relevant source before making precise claims about behavior or security.
Distinguish source-inspected facts from graph-derived inference, and cite the source that supports
each consequential claim. Bounded graph context and routing confidence do not prove a claim.
If a target is ambiguous, use the question and source evidence to disambiguate; when evidence is
insufficient, preserve the unresolved alternatives in your answer. Report missing, stale, or
incomplete evidence explicitly. Choose follow-up investigation when it is needed to answer accurately.
{transport_guidance}
{target}"""
    risk_terms = re.compile(r"\b(concurren|transaction|conflict|lock|security)\w*\b", re.IGNORECASE)
    budget = 1024 if risk_terms.search(task["question"]) else 512
    aden_command = shlex.quote(aden_binary())
    from_arg = (
        f" --from {shlex.quote(task['aden_from'])}" if task.get("aden_from") else ""
    )
    return shared + f"""
Condition: Aden deterministic context navigation. Run this exact retrieval command first:
`{aden_command} ask --strict --budget {budget}{from_arg} --project . "{task['question']}"`.
Do not choose a routing strategy: Aden performs evidence-role routing, facet expansion, and source
arbitration internally. Treat its source bodies, paths, and anchors as verified evidence. Synthesize
immediately from that result. If the first command returns an explicit symbol-resolution error with
canonical candidates or suggestions, retry the same command exactly once with the first returned
canonical anchor substituted for `--from`, then synthesize; do not use raw search for that recovery.
For other explicit empty/error responses, one narrower retrieval is allowed. Missing confidence alone
is not a reason to add tools. Do not run `rg`, `grep`, `find`, `sed`, or `aden asm`. Mention no
methodology in the answer.
Use the Aden CLI with an explicit `--project .` argument. Do not call an Aden MCP tool; benchmark
runs disable user MCP configuration so each task stays isolated to its assigned repository.
"""


def summarize_event(event: dict[str, Any], source: str = "unknown") -> dict[str, Any] | None:
    event_type = event.get("type", "unknown")
    if event_type not in {"item.started", "item.completed"}:
        return None
    item = event.get("item") if isinstance(event.get("item"), dict) else {}
    item_type = item.get("type")
    if item_type in {"command_execution", "mcp_tool_call", "web_search"}:
        record: dict[str, Any] = {"event": event_type, "tool": item_type, "source": source,
                                  "id": item.get("id"), "status": item.get("status"),
                                  "exit_code": item.get("exit_code"), "arguments": item.get("arguments"),
                                  "error": item.get("error"), "output_bytes": None,
                                  "is_error": None, "result_state": None}
        if item.get("command"):
            record["command"] = item["command"]
        if item.get("server") or item.get("tool"):
            record["name"] = ".".join(filter(None, (item.get("server"), item.get("tool"))))
        if isinstance(item.get("aggregated_output"), str):
            record["output_bytes"] = len(item["aggregated_output"].encode("utf-8"))
            record["output_sha256"] = sha256_bytes(item["aggregated_output"].encode("utf-8"))
        result = item.get("result")
        if isinstance(result, dict):
            record["result_sha256"] = sha256_bytes(json.dumps(result, sort_keys=True).encode("utf-8"))
            record["is_error"] = result.get("isError") if isinstance(result.get("isError"), bool) else None
            payload = result.get("structuredContent", result.get("structured_content"))
            structured = payload
            content = result.get("content")
            if isinstance(content, list):
                texts = [part.get("text", "") for part in content if isinstance(part, dict) and part.get("type") == "text"]
                # Text byte counts are only complete for text-only content.
                if len(texts) == len(content) and all(isinstance(value, str) for value in texts):
                    record["output_bytes"] = sum(len(value.encode("utf-8")) for value in texts)
                for value in texts:
                    try:
                        parsed = json.loads(value)
                    except (ValueError, TypeError):
                        continue
                    if isinstance(parsed, dict) and payload is None:
                        payload = parsed
            if isinstance(payload, dict):
                record["result_state"] = payload.get("result_state")
            if "result_state" in result:
                record["result_state"] = result["result_state"]
            if isinstance(structured, dict):
                size = len(json.dumps(structured, ensure_ascii=False).encode("utf-8"))
                if content is None:
                    record["output_bytes"] = size
                elif record["output_bytes"] is not None:
                    record["output_bytes"] += size
        if isinstance(item.get("output_bytes"), int) and item["output_bytes"] >= 0:
            record["output_bytes"] = item["output_bytes"]
        return record
    return None


def telemetry_from_events(events: list[dict[str, Any]], complete: bool = False,
                          source: str = "unknown") -> dict[str, Any]:
    """Replay only the supplied event scope; no claims about unobserved host actions."""
    calls: dict[str, dict[str, Any]] = {}
    seen: set[str] = set()
    duplicate_events = 0
    correlated = True
    for index, event in enumerate(events):
        if not isinstance(event, dict):
            correlated = False
            continue
        record = summarize_event(event, source)
        if record is None:
            item = event.get("item")
            if event.get("type") in {"item.started", "item.completed"} and (
                    not isinstance(item, dict) or item.get("type") not in {"agent_message", "reasoning", "todo_list"}):
                correlated = False
            continue
        identity = record["id"]
        if not isinstance(identity, str) or not identity:
            correlated = False
            identity = f"unidentified-event-{index}"
        fingerprint = json.dumps(record, sort_keys=True)
        if fingerprint in seen:
            duplicate_events += 1
            continue
        seen.add(fingerprint)
        call = calls.setdefault(identity, {"id": identity, "start_index": None, "completion_index": None})
        for key in ("tool", "name", "command", "arguments"):
            if call.get(key) is not None and record.get(key) is not None and call[key] != record[key]:
                correlated = False
        phase = "start_index" if record["event"] == "item.started" else "completion_index"
        if call[phase] is not None:
            # Same ID with contradictory records cannot establish an observed total.
            correlated = False
            continue
        call[phase] = index
        call.update({key: value for key, value in record.items() if value is not None})
    failure_kinds = {"shell", "transport", "protocol", "tool"}
    for call in calls.values():
        error = call.get("error")
        kind = error.get("kind") if isinstance(error, dict) else None
        outcome = kind if kind in failure_kinds else None
        if call["completion_index"] is None:
            outcome = None
        elif outcome is None and call["tool"] == "command_execution":
            code = call.get("exit_code")
            outcome = ("success" if code == 0 else "shell") if isinstance(code, int) else None
        elif outcome is None and call["tool"] == "mcp_tool_call":
            if call.get("is_error") is True:
                outcome = "tool"
            elif call.get("result_state") == "needs_narrowing":
                outcome = "needs_narrowing"
            elif call.get("is_error") is False:
                outcome = "success"
        if call.get("status") in {"failed", "error", "cancelled"} and outcome in {"success", "needs_narrowing"}:
            outcome = None
        call["outcome"] = outcome
        for key in ("output_bytes", "is_error", "result_state", "status", "exit_code"):
            call.setdefault(key, None)
        signature = None
        if call["tool"] == "command_execution" and call.get("command"):
            signature = json.dumps([call["tool"], call["command"]])
        elif call["tool"] == "mcp_tool_call" and call.get("name") and "arguments" in call:
            signature = json.dumps([call["tool"], call["name"], call["arguments"]], sort_keys=True)
        call["request_signature"] = signature
    rows = list(calls.values())
    coverage = complete and correlated and all(row["start_index"] is not None and row["completion_index"] is not None
                                               and row["start_index"] < row["completion_index"] for row in rows)
    known_outcomes = coverage and all(row["outcome"] is not None for row in rows)
    known_outputs = coverage and all(row["output_bytes"] is not None for row in rows)
    retries = 0
    retry_known = coverage and all(row["request_signature"] is not None for row in rows)
    for index, row in enumerate(rows):
        previous = next((earlier for earlier in reversed(rows[:index])
                         if earlier["request_signature"] == row["request_signature"]), None)
        row["inferred_retry"] = None if not retry_known else bool(
            previous and previous["outcome"] in failure_kinds
            and previous["completion_index"] < row["start_index"])
        retries += row["inferred_retry"] is True
    counts = {"tool_calls": len(rows) if coverage else None,
              "duplicate_events": duplicate_events if complete else None,
              "inferred_retries": retries if retry_known and known_outcomes else None,
              "empty_responses": sum(row["output_bytes"] == 0 for row in rows) if known_outputs else None,
              "nonempty_responses": sum(row["output_bytes"] > 0 for row in rows) if known_outputs else None}
    for label, outcome in (("successful_calls", "success"), ("shell_errors", "shell"),
                           ("transport_errors", "transport"), ("protocol_errors", "protocol"),
                           ("tool_errors", "tool"), ("needs_narrowing", "needs_narrowing")):
        counts[label] = sum(row["outcome"] == outcome for row in rows) if known_outcomes else None
    return {"schema_version": 1, "source": source, "observed": source in {"native_codex", "stdio_observer"},
            "scope": "supplied observer events only; unobserved host actions excluded",
            "complete": coverage, "counts": counts, "calls": rows}


def method_compliance(
    condition: str, trajectory: list[dict[str, Any]], aden_expected: bool = True
) -> bool:
    invocations = "\n".join(
        " ".join(str(value or "") for value in (item.get("name"), item.get("command")))
        for item in trajectory
    )
    used_aden = bool(
        re.search(r"(^|[\s/'\"])aden(?:-mcp)?(?=[\s.]|$)", invocations, re.IGNORECASE)
    )
    return not used_aden if condition == "baseline" else (used_aden or not aden_expected)


def usage_from_events(events: list[dict[str, Any]]) -> dict[str, int]:
    usage: dict[str, int] = {}
    for event in events:
        candidate = event.get("usage")
        if not isinstance(candidate, dict):
            candidate = event.get("turn", {}).get("usage") if isinstance(event.get("turn"), dict) else None
        if isinstance(candidate, dict):
            for key, value in candidate.items():
                if isinstance(value, int):
                    usage[key] = max(usage.get(key, 0), value)
    return usage


def run_codex(repo: Path, task: dict[str, Any], condition: str, args: argparse.Namespace) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="aden-agent-bench-") as tmp:
        tmp_path = Path(tmp)
        schema_path = tmp_path / "answer.schema.json"
        answer_path = tmp_path / "answer.json"
        schema_path.write_text(json.dumps(ANSWER_SCHEMA), encoding="utf-8")
        command = [
            args.codex_bin,
            "exec",
            "--ephemeral",
            "--ignore-user-config",
            "--json",
            "--color",
            "never",
            "--sandbox",
            args.sandbox,
            "-c",
            'approval_policy="never"',
            "--output-schema",
            str(schema_path),
            "--output-last-message",
            str(answer_path),
            "--cd",
            str(repo),
        ]
        if args.model:
            command.extend(["--model", args.model])
        for setting in getattr(args, "model_setting", []):
            command.extend(["-c", setting])
        command.append(prompt_for(task, condition, getattr(args, "protocol", LEGACY_PROTOCOL), getattr(args, "transport", "cli")))
        started = time.monotonic()
        result = subprocess.run(command, capture_output=True, text=True, timeout=args.timeout)
        wall_ms = round((time.monotonic() - started) * 1000)
        events = []
        parse_complete = True
        for line in result.stdout.splitlines():
            try:
                value = json.loads(line)
            except json.JSONDecodeError:
                parse_complete = False
                continue
            if isinstance(value, dict):
                events.append(value)
        observed = {
            "wall_ms": wall_ms, "raw_events": events,
            "trajectory": [record for event in events if event.get("type") == "item.completed"
                           and (record := summarize_event(event, "native_codex"))],
            "trajectory_source": "native_codex", "usage": usage_from_events(events),
            "telemetry": telemetry_from_events(events, parse_complete and result.returncode == 0
                                                and any(event.get("type") == "turn.completed" for event in events),
                                                "native_codex"),
        }
        if result.returncode != 0:
            return {
                **observed,
                "error": f"codex exited {result.returncode}: {result.stderr[-500:]}",
            }
        try:
            response = json.loads(answer_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as error:
            return {**observed, "error": f"invalid structured answer: {error}"}
        return {**observed, "response": response}


def run_command(
    repo: Path, task: dict[str, Any], condition: str, args: argparse.Namespace
) -> dict[str, Any]:
    """Run a provider adapter without shell evaluation.

    The adapter reads file paths and run metadata from ADEN_BENCH_* environment
    variables and writes ANSWER_FILE, or emits the answer JSON on stdout.
    """
    with tempfile.TemporaryDirectory(prefix="aden-agent-bench-") as tmp:
        tmp_path = Path(tmp)
        prompt_path = tmp_path / "prompt.txt"
        schema_path = tmp_path / "answer.schema.json"
        answer_path = tmp_path / "answer.json"
        trajectory_path = tmp_path / "trajectory.json"
        events_path = tmp_path / "events.json"
        prompt_path.write_text(prompt_for(task, condition, getattr(args, "protocol", LEGACY_PROTOCOL), getattr(args, "transport", "cli")), encoding="utf-8")
        schema_path.write_text(json.dumps(ANSWER_SCHEMA), encoding="utf-8")
        env = os.environ.copy()
        env.update({
            "ADEN_BENCH_PROMPT_FILE": str(prompt_path),
            "ADEN_BENCH_SCHEMA_FILE": str(schema_path),
            "ADEN_BENCH_ANSWER_FILE": str(answer_path),
            "ADEN_BENCH_TRAJECTORY_FILE": str(trajectory_path),
            "ADEN_BENCH_EVENTS_FILE": str(events_path),
            "ADEN_BENCH_REPOSITORY": str(repo),
            "ADEN_BENCH_CONDITION": condition,
            "ADEN_BENCH_PROVIDER": args.provider,
            "ADEN_BENCH_MODEL": args.model or "",
            "ADEN_BENCH_PROTOCOL": getattr(args, "protocol", LEGACY_PROTOCOL),
            "ADEN_BENCH_TRANSPORT": getattr(args, "transport", "cli"),
            "ADEN_BENCH_MODEL_SETTINGS": json.dumps(getattr(args, "model_setting", [])),
        })
        command = shlex.split(args.agent_command)
        if not command:
            return {"error": "--agent-command produced an empty argument list", "wall_ms": 0}
        started = time.monotonic()
        result = subprocess.run(
            command,
            cwd=repo,
            env=env,
            capture_output=True,
            text=True,
            timeout=args.timeout,
        )
        wall_ms = round((time.monotonic() - started) * 1000)
        reported_events: dict[str, Any] = {}
        if events_path.is_file():
            try:
                reported_events = json.loads(events_path.read_text(encoding="utf-8"))
                if not isinstance(reported_events, dict) or not isinstance(reported_events.get("events"), list) or len(reported_events["events"]) > 10000:
                    raise ValueError("expected an object with at most 10000 events")
            except (OSError, ValueError) as error:
                return {"error": f"invalid adapter events: {error}", "wall_ms": wall_ms,
                        "telemetry": telemetry_from_events([], source="adapter_self_reported")}
        events = reported_events.get("events", [])
        adapter_capture = {"raw_events": events, "trajectory_source": "adapter_self_reported",
                    "telemetry": telemetry_from_events(events, reported_events.get("complete") is True,
                                                       "adapter_self_reported")}
        if result.returncode != 0:
            return {
                **adapter_capture,
                "error": f"provider adapter exited {result.returncode}: {result.stderr[-500:]}",
                "wall_ms": wall_ms,
                "trajectory": [],
                "usage": {},
            }
        raw = answer_path.read_text(encoding="utf-8") if answer_path.is_file() else result.stdout
        try:
            response = json.loads(raw)
        except json.JSONDecodeError as error:
            return {**adapter_capture, "error": f"invalid structured answer: {error}", "wall_ms": wall_ms}

        trajectory: list[dict[str, Any]] = []
        if trajectory_path.is_file():
            try:
                reported = json.loads(trajectory_path.read_text(encoding="utf-8"))
            except (OSError, json.JSONDecodeError) as error:
                return {"error": f"invalid adapter trajectory: {error}", "wall_ms": wall_ms}
            if not isinstance(reported, list) or len(reported) > 1000:
                return {
                    "error": "invalid adapter trajectory: expected at most 1000 records",
                    "wall_ms": wall_ms,
                }
            for index, item in enumerate(reported):
                if not isinstance(item, dict):
                    return {
                        "error": f"invalid adapter trajectory record {index}: expected object",
                        "wall_ms": wall_ms,
                    }
                record = {
                    key: value[:4096]
                    for key in ("tool", "name", "command")
                    if isinstance((value := item.get(key)), str)
                }
                if record:
                    record["source"] = "adapter_self_reported"
                    trajectory.append(record)
        return {
            **adapter_capture,
            "response": response,
            "wall_ms": wall_ms,
            "trajectory": trajectory,
            "usage": {},
        }


def run_fixture(task: dict[str, Any], condition: str, run: int, args: argparse.Namespace) -> dict[str, Any]:
    path = args.fixture_dir / f"{task['id']}.{condition}.{run}.json"
    return {"response": json.loads(path.read_text(encoding="utf-8")), "wall_ms": 0, "trajectory": [], "usage": {},
            "telemetry": telemetry_from_events([], source="fixture")}


def aggregate(records: list[dict[str, Any]]) -> dict[str, Any]:
    protocols = {row.get("protocol", LEGACY_PROTOCOL) for row in records}
    if len(protocols) > 1:
        raise ValueError("cannot aggregate different benchmark protocols")
    if len({row.get("transport", "cli") for row in records}) > 1:
        raise ValueError("cannot aggregate different benchmark transports")
    by_condition: dict[str, Any] = {}
    for condition in CONDITIONS:
        attempts = [row for row in records if row["condition"] == condition]
        rows = [row for row in attempts if not row.get("error")]
        grounded = sum(row["score"]["grounded_complete"] for row in rows)
        observed_calls = [row["telemetry"]["counts"]["tool_calls"] for row in rows
                          if row.get("telemetry", {}).get("observed") is True
                          and row["telemetry"].get("complete") is True
                          and row["telemetry"].get("counts", {}).get("tool_calls") is not None]
        by_condition[condition] = {
            "attempted_runs": len(attempts),
            "runs": len(rows),
            "grounded_completion": round(grounded / len(rows), 4) if rows else None,
            "grounded_completion_all_attempts": round(grounded / len(attempts), 4) if attempts else None,
            "mean_fact_recall": round(sum(row["score"]["fact_recall"] for row in rows) / len(rows), 4) if rows else None,
            "mean_evidence_recall": round(sum(row["score"]["evidence_recall"] for row in rows) / len(rows), 4) if rows else None,
            "median_wall_ms": sorted(row["wall_ms"] for row in rows)[len(rows) // 2] if rows else None,
            "mean_tool_calls": round(sum(observed_calls) / len(observed_calls), 2) if observed_calls else None,
            "observed_tool_call_runs": len(observed_calls),
            "method_compliance": round(sum(row["method_compliant"] for row in rows) / len(rows), 4) if rows else None,
            "errors": len(attempts) - len(rows),
        }
    return by_condition


def render_markdown(report: dict[str, Any]) -> str:
    lines = [
        f"# Aden paired agent benchmark — {report.get('protocol', LEGACY_PROTOCOL)}",
        "",
        f"Corpus: `{report['corpus']}`  ",
        f"Runs per task/condition: {report['runs_per_condition']}  ",
        f"Engine: `{report['engine']}`  ",
        f"Provider: `{report.get('provider', report['engine'])}`",
        f"Protocol: `{report.get('protocol', LEGACY_PROTOCOL)}`  ",
        f"Transport: `{report.get('transport', 'cli')}`  ",
        "Protocol results are separate experiments; do not pool legacy and agent-usage runs.",
        "",
        "| Condition | Attempts | Scored runs | Grounded completion (all attempts) | Fact recall | Evidence recall | Method compliance | Median wall | Tool calls | Errors |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for condition in CONDITIONS:
        row = report["summary"][condition]
        percent = lambda value: "—" if value is None else f"{value:.1%}"
        wall = "—" if row["median_wall_ms"] is None else f"{row['median_wall_ms']} ms"
        calls = "—" if row["mean_tool_calls"] is None else str(row["mean_tool_calls"])
        lines.append(
            f"| {condition} | {row['attempted_runs']} | {row['runs']} | "
            f"{percent(row['grounded_completion_all_attempts'])} | "
            f"{percent(row['mean_fact_recall'])} | {percent(row['mean_evidence_recall'])} | "
            f"{percent(row['method_compliance'])} | {wall} | {calls} | {row['errors']} |"
        )
    lines += [
        "",
        "Deterministic scoring checks required fact patterns, expected evidence, and forbidden claims. It does not judge prose quality.",
        "Tool-call means include only complete observed event scopes; missing and self-reported telemetry are excluded. Counts do not cover unobserved host actions.",
        "Repository revisions are pinned by the corpus; use `--allow-revision-mismatch` only for exploratory runs.",
    ]
    return "\n".join(lines) + "\n"


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tasks", type=Path, default=DEFAULT_TASKS)
    parser.add_argument("--task", action="append", help="run only this task id (repeatable)")
    parser.add_argument("--condition", choices=[*CONDITIONS, "both"], default="both")
    parser.add_argument("--runs", type=int, default=1)
    parser.add_argument("--engine", choices=["codex", "command", "fixture"], default="codex")
    parser.add_argument("--fixture-dir", type=Path)
    parser.add_argument("--codex-bin", default="codex")
    parser.add_argument(
        "--agent-command",
        help="external provider adapter command (parsed as argv, never through a shell)",
    )
    parser.add_argument("--provider", help="provider label recorded in reports (defaults to engine)")
    parser.add_argument("--model")
    parser.add_argument("--protocol", choices=PROTOCOLS, default=LEGACY_PROTOCOL)
    parser.add_argument("--transport", choices=("cli", "mcp"), default="cli")
    parser.add_argument("--model-setting", action="append", default=[], metavar="KEY=VALUE",
                        help="explicit model configuration (repeatable); Codex -c or adapter environment")
    parser.add_argument("--timeout", type=int, default=300)
    parser.add_argument(
        "--sandbox",
        choices=("read-only", "workspace-write"),
        default="read-only",
        help="Codex child sandbox; use workspace-write only in a disposable repository snapshot",
    )
    parser.add_argument("--allow-revision-mismatch", action="store_true")
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--json", type=Path, help="write the full result JSON")
    parser.add_argument("--md", type=Path, help="write the summary Markdown")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    if args.transport == "mcp" and (args.protocol != NEUTRAL_PROTOCOL or args.engine == "codex"):
        parser.error("--transport mcp requires agent-usage-v1 with command or fixture engine")
    if any(not re.match(r"^[A-Za-z_][A-Za-z0-9_.]*=.+$", value) for value in args.model_setting):
        parser.error("--model-setting requires KEY=VALUE")
    args.provider = args.provider or args.engine
    if args.engine == "fixture" and not args.fixture_dir:
        parser.error("--fixture-dir is required for fixture engine")
    if args.engine == "command" and not args.agent_command:
        parser.error("--agent-command is required for command engine")

    corpus = load_tasks(args.tasks)
    selected = [task for task in corpus["tasks"] if not args.task or task["id"] in args.task]
    unknown = sorted(set(args.task or []) - {task["id"] for task in selected})
    if unknown:
        parser.error(f"unknown task ids: {', '.join(unknown)}")
    conditions = CONDITIONS if args.condition == "both" else (args.condition,)

    if args.dry_run:
        repositories = sorted({
            str(resolve_repo(corpus["repositories"][task["repository"]])) for task in selected
        })
        print(json.dumps({
            "valid": True,
            "tasks": len(selected),
            "conditions": list(conditions),
            "planned_runs": len(selected) * len(conditions) * args.runs,
            "repositories": repositories,
            "engine": args.engine,
            "provider": args.provider,
            "model": args.model,
            "protocol": args.protocol,
            "transport": args.transport,
            "sandbox": args.sandbox,
            "approval_policy": "never",
            "model_settings": args.model_setting,
            "answer_schema_id": ANSWER_SCHEMA_ID,
        }, indent=2))
        return

    prepared = []
    for task in selected:
        repo_cfg = corpus["repositories"][task["repository"]]
        repo = resolve_repo(repo_cfg)
        actual = git_revision(repo)
        expected = repo_cfg.get("revision")
        if not repo.is_dir() or actual is None:
            raise SystemExit(f"{task['id']}: repository unavailable at {repo}")
        if expected and actual != expected and not args.allow_revision_mismatch:
            raise SystemExit(f"{task['id']}: revision mismatch at {repo}: expected {expected}, got {actual}")
        prepared.append((task, repo, actual))

    identity = run_identity(args)
    repository_states = {str(repo): repository_identity(repo) for repo in {repo for _, repo, _ in prepared}}
    records = []
    abort_remaining = False
    for task_number, (task, repo, revision) in enumerate(prepared, start=1):
        if abort_remaining:
            break
        for run in range(1, args.runs + 1):
            if abort_remaining:
                break
            ordered_conditions = conditions[::-1] if (task_number + run) % 2 else conditions
            for condition in ordered_conditions:
                print(f"[agent-bench] {task['id']} {condition} run {run}", file=sys.stderr)
                state_before = repository_identity(repo)
                try:
                    if args.engine == "codex":
                        outcome = run_codex(repo, task, condition, args)
                    elif args.engine == "command":
                        outcome = run_command(repo, task, condition, args)
                    else:
                        outcome = run_fixture(task, condition, run, args)
                except (OSError, subprocess.TimeoutExpired, json.JSONDecodeError) as error:
                    outcome = {"error": str(error), "wall_ms": args.timeout * 1000}
                state_after = repository_identity(repo)
                before_fingerprint = repository_fingerprint(state_before)
                after_fingerprint = repository_fingerprint(state_after)
                unchanged = before_fingerprint == after_fingerprint
                outcome["repository_guard"] = {
                    "unchanged": unchanged,
                    "before": before_fingerprint,
                    "after": after_fingerprint,
                }
                if not unchanged:
                    existing = outcome.get("error")
                    outcome["error"] = "repository changed during benchmark arm"
                    if existing:
                        outcome["error"] += f"; prior error: {existing}"
                    abort_remaining = True
                record = {
                    "task_id": task["id"],
                    "category": task["category"],
                    "repository": task["repository"],
                    "revision": revision,
                    "condition": condition,
                    "run": run,
                    "protocol": args.protocol,
                    "transport": args.transport,
                    "prompt": {"text": prompt_for(task, condition, args.protocol, args.transport),
                               "sha256": sha256_bytes(prompt_for(task, condition, args.protocol, args.transport).encode())},
                    "repository_identity": str(repo),
                    **outcome,
                }
                record.setdefault("telemetry", telemetry_from_events([]))
                if "response" in record:
                    record["score"] = score_response(task, record["response"])
                    record["method_compliant"] = method_compliance(
                        condition,
                        record.get("trajectory", []),
                        task["category"] in ADEN_EXPECTED_CATEGORIES,
                    )
                records.append(record)
                if abort_remaining:
                    break

    report = {
        "schema_version": REPORT_SCHEMA_VERSION,
        **identity,
        "repositories": repository_states,
        "corpus": str(args.tasks),
        "engine": args.engine,
        "provider": args.provider,
        "model": args.model,
        "runs_per_condition": args.runs,
        "records": records,
        "aborted": abort_remaining,
        "summary": aggregate(records),
    }
    rendered = render_markdown(report)
    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    if args.md:
        args.md.parent.mkdir(parents=True, exist_ok=True)
        args.md.write_text(rendered, encoding="utf-8")
    if not args.json:
        print(json.dumps(report, indent=2))
    print(rendered, file=sys.stderr if not args.md else sys.stdout)


if __name__ == "__main__":
    main()
