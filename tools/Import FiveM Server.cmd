@echo off
setlocal
"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -STA -File "%~dp0tools\import-fivem.ps1"
if errorlevel 1 (
    echo Import failed. Review the error above.
    pause
    exit /b 1
)
exit /b 0
