@echo off
setlocal
title Install Deck
set "HERE=%~dp0Deck"
set "PREPARE=%HERE%\prepare.ps1"
set "TARGET=%LOCALAPPDATA%\Deck"
set "REPORT=%TEMP%\deck-prepare.txt"
echo Windows will ask for permission to let Deck through the firewall,
echo leave its program folder out of Defender scans, and stay awake while
echo plugged in. Choose Yes.
echo.
powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "$ErrorActionPreference = 'Stop'; $q = [char]34; $list = '-NoProfile -ExecutionPolicy Bypass -File ' + $q + $env:PREPARE + $q + ' -Deck ' + $q + $env:TARGET + $q + ' -Report ' + $q + $env:REPORT + $q; $p = Start-Process powershell.exe -Verb RunAs -WindowStyle Hidden -Wait -PassThru -ArgumentList $list; exit $p.ExitCode"
if errorlevel 1 (
    echo.
    echo Deck was not installed: Windows did not get permission. Run this again.
    pause
    exit /b 1
)
type "%REPORT%"
"%HERE%\packages\x86_64-pc-windows-msvc\deck.exe" setup "%HERE%"
echo.
pause
