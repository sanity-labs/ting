"""Opt-in Lunaroute smoke test using only a disposable ting and synthetic evidence."""

import json
import os
from pathlib import Path
import subprocess

from e2e import BIN, Ting


def live(t):
    t.call("join", t.ting_id, actor="a")
    path = Path(t.tmp) / "providers.toml"
    path.write_text("""version = 1
[providers.lunaroute]
family = "openai-compatible"
base_url_env = "LUNAROUTE_BASE_URL"
credential_env = "LUNAROUTE_API_KEY"
[providers.lunaroute.models."deepseek-4.1-flash"]
protocol = "openai-chat"
capabilities = ["tools"]
""")
    t.env.update(
        TING_MODELS_FILE=str(path),
        LUNAROUTE_BASE_URL=os.environ["LUNAROUTE_BASE_URL"],
        LUNAROUTE_API_KEY=os.environ["LUNAROUTE_API_KEY"],
    )
    t.restart_automation()
    result = t.shell("""mkdir -p /.config /plans /decisions
cat > /.config/models.toml <<'END'
version = 1
[roles.answer]
description = "Research the museum opening"
routes = [{provider="lunaroute", model="deepseek-4.1-flash"}]
END
echo 'Draft museum opening plan: Monday, north entrance.' >/plans/draft.md
echo 'Final decision: museum opens Thursday at the east entrance. This supersedes the draft because the north lift needs repair.' >/decisions/opening.md""")
    t.assertEqual(result["exit_code"], 0)
    before = t.call("history", "current", actor="a")
    run = subprocess.run(
        [BIN / "ting", "answer", "--json"],
        env=dict(t.env, CODEX_THREAD_ID="a"),
        input="When and where will the museum open? Why did plans change? Cite the final decision by absolute path.",
        capture_output=True, text=True, timeout=95,
    )
    t.assertEqual(run.returncode, 0, run.stderr)
    report = json.loads(run.stdout)
    print(json.dumps(report, indent=2, ensure_ascii=False))
    t.assertEqual(report["role"], "answer")
    t.assertGreaterEqual(report["tools"], 2)
    for word in ["thursday", "east", "/decisions/opening.md"]:
        t.assertIn(word, report["answer"].lower())
    t.assertEqual(t.call("history", "current", actor="a"), before)


if __name__ == "__main__":
    fixture = Ting()
    try:
        fixture.setUp()
        live(fixture)
    finally:
        fixture.doCleanups()
