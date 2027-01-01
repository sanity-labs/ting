"""Opt-in smoke test on a disposable ting. Sends only synthetic data to LunaRoute."""

import json
import os
import time
from pathlib import Path

from e2e import Ting


def live(t):
    t.automation_setup()
    config = Path(t.tmp) / "providers.toml"
    config.write_text("""version = 1
[providers.gateway]
family = "openai-compatible"
base_url_env = "LUNAROUTE_BASE_URL"
credential_env = "LUNAROUTE_API_KEY"
[providers.gateway.models.djev]
protocol = "systemone"
capabilities = ["binary"]
""")
    t.env.update(
        TING_MODELS_FILE=str(config),
        LUNAROUTE_BASE_URL=os.environ["LUNAROUTE_BASE_URL"],
        LUNAROUTE_API_KEY=os.environ["LUNAROUTE_API_KEY"],
    )
    t.restart_automation()
    result = t.shell("""set -e
cat > /.config/models.toml <<'END'
version = 1
[roles.decision]
description = "Assess evidence"
routes = [{provider="gateway", model="djev"}]
END
mkdir /docs
echo 'To log in to Acorn today, choose Sign In and enter your email.' >'/docs/login guide.md'
echo 'Acorn was the original name of Oak when we launched in 2019.' >/docs/history.md
echo 'Acorn is the name of our office dog.' >/docs/pets.txt
""")
    t.assertEqual(result["exit_code"], 0, result)

    def run(script):
        start = time.monotonic()
        reply = t.call("exec", script, actor="a")
        print(f"{time.monotonic() - start:.2f}s", script, reply["stdout"], sep="\n")
        return reply["stdout"]

    question = "-q 'How do I sign in to Acorn?'"
    claims = "-s 'This file gives sign-in instructions.' -s 'This file mentions a dog.'"
    run(f"decide -g '/docs/*.*' {question} {claims}")
    data = json.loads(run(f"decide -g '/docs/*.md' -g '/docs/*.*' {question} {claims} --json"))
    rows = data["items"]
    t.assertEqual(len(rows), 3)
    t.assertEqual(
        [r["relevance"] for r in rows], sorted((r["relevance"] for r in rows), reverse=True)
    )
    t.assertTrue(all(len(r["probabilities"]) == 2 for r in rows))
    run(f"set -o pipefail; ting search -l Acorn /docs | decide --paths {question} --tsv | head -n 1")
    run(f"cat /docs/pets.txt | decide {claims}")

    # The distinguishing evidence and FTS term are at the very end of 64 KiB.
    filler = (
        "Each parcel is registered with the office before the driver starts the morning round. "
        "The clerk checks the address and the weight. "
    )
    for city in ["Helsinki", "Oslo"]:
        tail = f"\nThe final dispatch destination is {city}."
        body = (filler * 600)[:65536 - len(tail)] + tail
        t.assertEqual(len(body.encode()), 65536)
        t.call("cp", "-", f":/docs/{city}.txt", data=body, actor="a")
    scores = run(
        "ting search -l dispatch /docs | decide --paths --tsv "
        "-s 'The final dispatch destination is Helsinki.'"
    )
    t.assertEqual(len(scores.splitlines()), 2)


if __name__ == "__main__":
    fixture = Ting("test_decide_shell")
    try:
        fixture.setUp()
        live(fixture)
    finally:
        fixture.doCleanups()
