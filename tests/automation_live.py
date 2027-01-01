"""Opt-in live gateway smoke test. Only a disposable daemon and synthetic data."""

from pathlib import Path
import os
from automation_models import DIR, ROLES
from e2e import Ting

SCRIPT = """# ting: name = Proofreader
from ting import custodian, decision, subscribe
from pathlib import Path
@subscribe("/notice", events="resource")
def update(event):
    result = decision(role="judge",state="The museum opens on Tuesday.",
        questions={"tuesday":{"type":"binary","instructions":"Does the museum open on Tuesday?"}})
    if result.answers["tuesday"].probability < 0.5:
        raise ValueError("Unexpected classification")
    result = custodian(role="review",prompt="prompts/editor.md",
        mission="Read /article with cat. Change its opening day to Tuesday using echo. Verify the edit using cat and report what changed.")
    Path("/report").write_text(result.report)
"""


def live(t):
    t.automation_setup()
    path = Path(t.tmp) / "providers.toml"
    path.write_text("""version = 1
[providers.fixture]
family="openai-compatible"
base_url_env="GATEWAY_BASE_URL"
credential_env="GATEWAY_API_KEY"
[providers.fixture.models.djev]
protocol="systemone"
capabilities=["binary"]
[providers.fixture.models."deepseek-4.1-flash"]
protocol="openai-chat"
capabilities=["tools"]
""")
    t.env.update(
        TING_MODELS_FILE=str(path),
        GATEWAY_BASE_URL=os.environ["LUNAROUTE_BASE_URL"],
        GATEWAY_API_KEY=os.environ["LUNAROUTE_API_KEY"],
    )
    t.restart_automation()
    roles = ROLES.replace('"check"', '"djev"').replace(
        '"writer"', '"deepseek-4.1-flash"'
    )
    result = t.shell(f"""mkdir -p {DIR}/prompts
echo 'Edit only /article. Work concisely.' >{DIR}/prompts/editor.md
echo 'The museum opens on Monday.' >/article
cat > /.config/models.toml <<'END'
{roles}
END
cat > {DIR}/edit.py <<'END'
{SCRIPT}
END""")
    t.assertEqual(result["exit_code"], 0)
    t.call("automation", "enable", "edit", actor="a")
    t.shell("echo change >/notice")
    run = t.terminal(timeout=180)
    kinds = [item["kind"] for item in run["operations"]["items"]]
    print("Run", run["status"], kinds)
    t.assertEqual(run["status"], "succeeded", run["details"].get("error"))
    t.assertIn("Tuesday", t.shell("cat /article")["stdout"])
    t.assertIn("Tuesday", t.shell("cat /report")["stdout"])
    print("Verified classification, edit and report")


if __name__ == "__main__":
    fixture = Ting("test_durable_mission")
    try:
        fixture.setUp()
        live(fixture)
    finally:
        fixture.doCleanups()
