@echo off
title VIctory Test 59 - DLSS FG 2x
"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -ExecutionPolicy Bypass -File "%~dp0PLAY-TEST59.ps1" -LabRoot "%~dp0..\..\.." -NoGpuProfile -FrameGen %*
pause
