@echo off
setlocal
set "TARGET=%~1"
if "%TARGET%"=="" set "TARGET=release"
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0build.ps1" -Target "%TARGET%"
exit /b %ERRORLEVEL%
