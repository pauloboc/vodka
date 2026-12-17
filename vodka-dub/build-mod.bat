@echo off
rem Builds out\vodka-dub-<version>.zip. Arguments go to the script, e.g.: build-mod.bat -NoAudio
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\build-mod.ps1" %*
if errorlevel 1 (
  echo.
  echo Build failed. See the message above.
)
pause
