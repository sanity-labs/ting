"""Try per-file questions on a single ting. Preview by default, --live sends to LunaRoute."""

import argparse
import http.client
import json
import os
import subprocess
import sys
from urllib.parse import urlsplit

MAX_CALLS = 64
MAX_FILES = 32
MAX_BYTES = 16 * 1024


def ting(space, *args):
    raw = subprocess.check_output(
        ["ting", "--json", *args, "--in", space],
        stdin=subprocess.DEVNULL,
        timeout=15,
        env={k: v for k, v in os.environ.items() if k != "LUNAROUTE_API_KEY"},
    )
    return json.loads(raw)


def candidates(args):
    if args.scope != "-":
        query = ["--text", args.text] if args.text else []
        return ting(args.space, "search", "--kind", "file", "--scope", args.scope, *query)["items"]

    # A pipe supplies literal paths, never a pattern or a host filename.
    paths = {}
    for line in sys.stdin:
        path = line.removesuffix("\n")
        if not path.startswith("/") or any(s in ("", ".", "..") for s in path.split("/")[1:]):
            raise ValueError("Expected one absolute ting file path per line")
        paths[path] = None
        if len(paths) > MAX_FILES:
            raise ValueError("Too many files, narrow the input")
    return [ting(args.space, "meta", path) for path in paths]


def load(args):
    hits = candidates(args)
    if len(hits) > MAX_FILES:
        raise ValueError(f"Found {len(hits)} files, narrow to {MAX_FILES} or fewer")
    rows = []
    for hit in hits:
        row = {k: hit[k] for k in ("id", "path", "reference", "revision")}
        rows.append(row)
        if hit["kind"] != "file":
            row["error"] = "not_file"
            continue
        file = ting(args.space, "history", "show", hit["id"], "--at", str(hit["revision"]))
        if file["path"] != hit["path"] or file["id"] != hit["id"]:
            raise ValueError("Selection and history disagree")
        row["content_revision"] = file["revision"]
        if "content" not in file:
            row["error"] = "blob"
        elif not file["content"].strip():
            row["error"] = "empty"
        elif len(file["content"].encode()) > MAX_BYTES:
            row["error"] = "too_large"
        else:
            row["body"] = file["content"]
    return rows


def decide(body, questions):
    base = urlsplit(os.environ.get("LUNAROUTE_BASE_URL", "https://gw.lunaroute.com/v1"))
    if base.scheme != "https" or not base.hostname:
        raise ValueError("Expected an HTTPS LunaRoute endpoint")
    conn = http.client.HTTPSConnection(base.hostname, base.port, timeout=15)
    payload = {
        "model": "djev",
        "state": body,
        "questions": {key: {"type": "noul", "instructions": q} for key, q in questions.items()},
    }
    try:
        conn.request(
            "POST",
            base.path.rstrip("/") + "/systemone",
            json.dumps(payload),
            {
                "Authorization": "Bearer " + os.environ["LUNAROUTE_API_KEY"],
                "Content-Type": "application/json",
            },
        )
        response = conn.getresponse()
        if response.status != 200:
            raise ValueError(f"HTTP {response.status}")
        answers = json.loads(response.read(65536))["answers"]
    finally:
        conn.close()
    if answers.keys() != questions.keys():
        raise ValueError("Missing or unexpected answers")
    out = {}
    for key, a in answers.items():
        p = a["noul"]
        if a["type"] != "noul" or type(p) not in (int, float) or not 0 <= p <= 1:
            raise ValueError("Invalid probability")
        out[key] = p
    return out


def score(body, questions, batch):
    if batch:
        return decide(body, questions)
    # Hold the provider key fixed even when the caller reorders the questions.
    return {key: decide(body, {"q1": q})["q1"] for key, q in questions.items()}


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--in", dest="space", required=True, help="Ting ID or slug")
    parser.add_argument("scope", help="Absolute ting path or quoted glob, or - for paths on stdin")
    parser.add_argument("--text", help="Ting full-text query within scope")
    parser.add_argument(
        "-q", action="append", required=True, help="Yes/no question or statement, repeatable"
    )
    parser.add_argument(
        "--live", action="store_true", help="Send questions and full eligible file bodies to djev"
    )
    parser.add_argument(
        "--batch",
        action="store_true",
        help="Ask all questions together per file (can change probabilities)",
    )
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    if args.scope == "-" and args.text is not None:
        parser.error("Use either stdin or a search")
    if args.scope != "-" and not args.scope.startswith("/"):
        parser.error("Use an absolute ting scope")
    if args.text is not None and not args.text.strip():
        parser.error("Expected nonempty search text")
    if len(args.q) > 8 or any(not q.strip() for q in args.q):
        parser.error("Expected 1–8 nonempty questions")
    if args.live and not os.environ.get("LUNAROUTE_API_KEY"):
        parser.error("--live needs LUNAROUTE_API_KEY")

    questions = {f"q{i}": q for i, q in enumerate(args.q, 1)}
    rows = load(args)
    calls = sum("body" in row for row in rows) * (1 if args.batch else len(questions))
    if calls > MAX_CALLS:
        parser.error(f"Would make {calls} requests, narrow to {MAX_CALLS} or fewer")
    if not args.live:
        print(f"Preview only. Would make {calls} djev requests.", file=sys.stderr)
    failed = stopped = False
    for row in rows:
        body = row.pop("body", None)
        if body is None:
            failed = True
        elif not args.live:
            row["preview_bytes"] = len(body.encode())
        elif stopped:
            row["error"] = "not_sent"
        else:
            try:
                row["p"] = score(body, questions, args.batch)
            except (
                OSError,
                http.client.HTTPException,
                ValueError,
                KeyError,
                TypeError,
                AttributeError,
            ) as exc:
                print(f"Provider failed ({type(exc).__name__}), stopping dispatch", file=sys.stderr)
                row["error"] = "provider"
                failed = stopped = True

    if args.live:
        rows.sort(key=lambda row: -row.get("p", {}).get("q1", -1))
    if args.json:
        print(
            json.dumps(
                {
                    "preview": not args.live,
                    "model": "djev",
                    "batch": args.batch,
                    "questions": questions,
                    "items": rows,
                }
            )
        )
    else:
        for row in rows:
            if "p" in row:
                fields = [f"{row['p'][key]:.4f}" for key in questions]
            elif "error" in row:
                print(row["error"], row["reference"], sep="\t", file=sys.stderr)
                continue
            else:
                fields = ["preview", str(row["preview_bytes"])]
            print(*fields, row["reference"], sep="\t")
    return 2 if failed else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
