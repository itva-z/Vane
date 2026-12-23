@echo off
rem Vane one-click packager - see scripts\package.ps1 and docs\packaging.md
rem Usage: scripts\package.cmd [-Version 0.2.1] [-SkipUiBuild] [-SkipBuild] [-NoZip] [-NoRootSync] [-NoLaunchPrompt] [-Force]
rem On success package.ps1 itself prompts "press L to launch the new build";
rem keep a pause only on failure so a double-clicked window does not vanish.
setlocal
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0package.ps1" %*
set "EXITCODE=%ERRORLEVEL%"
if not "%EXITCODE%"=="0" (
  echo.
  pause
)
exit /b %EXITCODE%
