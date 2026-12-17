AmericasM developer diagnostics kit (PRIVATE - only for invited developers)

1. Close the game and the AmericasM launcher.
2. In this folder run (PowerShell or cmd):
     .\AmericasM-Setup.exe diag install --target "<your game folder>" --kit .
   Every file is checked against the AmericasM release signature before anything is written.
3. Start AmericasM as usual and press Play. Each game start is recorded to
     %LOCALAPPDATA%\AmericasM\diag\runs\<run id>\client\
4. Newest report:   AmericasM-Setup.exe diag report --open
   Newer diag kit:   AmericasM-Setup.exe diag update --target "<game folder>"   (needs gh, invited)
   Back to normal:   AmericasM-Setup.exe diag off --target "<game folder>"
   Add --json to any diag command for one machine-readable JSON line.

Full guide: docs\DIAGNOSTICS.md. For AI agents: docs\DIAGNOSTICS_AGENTS.md.
