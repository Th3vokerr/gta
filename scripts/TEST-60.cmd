@echo off
rem End the quoted directory argument with dots, not a backslash.
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0PLAY-TEST60.ps1" -LabRoot "%~dp0..\..\.." %*
pause
