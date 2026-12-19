# FiveM Lua startup checks

The nightly workflow runs `americasm-cli import-fivem` and the headless client/server
resource harness on 50 pinned resources. `sources.txt` records the repository and
full Git commit for each resource. This is a fixed compatibility corpus, selected
from the call-bearing entries of the framework corpus, with ESX menu dialog and
list substituted for the two HUD resources whose licenses were unclear.

The initial `baseline.json` records results from the Windows debug CLI at AmericasM
commit `0364174c`: 48 imports and nine successful startup receipts out of 50.
The Linux release CLI and container environment used by the nightly job still need
an initial CI run. A passing resource must import actual Lua, load into the harness,
execute at least ten ticks, exit successfully and report zero leaked handles.
A known failure is retried and reported by resource and failure category. A lost
success, a missing resource or any different failure fails the workflow, even when
the overall count has improved. Update the baseline only after verifying the change.

The nightly job uses a hosted Linux runner, read-only repository permission and no
persisted checkout credentials. It fetches the exact public commits, and executes
conversion and startup in separate, non-root, network-disabled containers with
bounded processes, memory and runtime. Only the individual conversion resource copy
is writable. No container gets the workspace, credentials, Docker socket or host
network. Upstream code and tool output are not published in the workflow summary.

Run the offline checks from the repository root with
`python3 -B tools/framework-parity/test_parity.py`. CI first builds the locked CLI,
then pulls the image digest specified by the workflow and runs
`python3 -B tools/framework-parity/parity.py`. The startup check does not exercise
in-game natives, UI behavior, a database or real multiplayer gameplay.
