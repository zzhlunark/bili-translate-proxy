@echo off
REM ============================================================
REM  Index-Translate local proxy - interactive console menu
REM  Choose start, stop, restart, autostart, status or exit.
REM ============================================================
SETLOCAL
SET SCRIPT_DIR=%~dp0
CD /D "%SCRIPT_DIR%"

SET "NATIVEEXE=%SCRIPT_DIR%index-translate-proxy.exe"
IF NOT EXIST "%NATIVEEXE%" SET "NATIVEEXE=%SCRIPT_DIR%target\release\index-translate-proxy.exe"
IF NOT EXIST "%NATIVEEXE%" SET "NATIVEEXE=%SCRIPT_DIR%target\debug\index-translate-proxy.exe"
IF EXIST "%NATIVEEXE%" GOTO NATIVE

SET PYEXE=py
%PYEXE% --version >nul 2>&1
IF ERRORLEVEL 1 SET PYEXE=python
%PYEXE% --version >nul 2>&1
IF ERRORLEVEL 1 GOTO NOPYTHON

%PYEXE% proxy.py serve %*
ENDLOCAL
GOTO :EOF

:NATIVE
"%NATIVEEXE%" menu %*
ENDLOCAL
GOTO :EOF

:NOPYTHON
echo [ERROR] Python not found. Install Python 3.8+ with "Add to PATH".
echo Download: https://www.python.org/downloads/
pause
ENDLOCAL
EXIT /B 1
