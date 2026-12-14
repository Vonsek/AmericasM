# AmericasM 1024-player load test

Simulates up to 1024 human-like players against one AmericasM server, with an optional real game
client among them, and records everything on both sides: server tick time, CPU per thread and core,
memory, bandwidth, UDP drops, Lua resource cost, crashes, a CPU profile; and for players: lag,
stutter, rubber-banding, visibility, frame times and crashes in the real game.

Start with [AGENT_PROMPT.md](AGENT_PROMPT.md): it is the complete, step-by-step instruction for
whoever (or whichever agent) runs the test.

Quick reference:

```bash
cd tools/loadtest/vps
sudo ./setup.sh                     # once: tools, tuning, build, smoke test
./suite.sh --quick                  # about 1 hour dry run
./suite.sh                          # the full suite, about 8 hours
./run.sh --stages "64 1024" --duration 120   # one custom run
./collect.sh ~/americasm-loadtest/suite-*    # pack results without secrets
```

```powershell
# Game PC: the real player, hidden and muted
pwsh -File tools\loadtest\client\play-hidden.ps1 -Server <vps-ip>:30120 -Minutes 45
```

The simulated players are `americasm-cli swarm` (`tools/americasm-cli/src/swarm.rs`); run
`americasm-cli swarm --help` for every option.
