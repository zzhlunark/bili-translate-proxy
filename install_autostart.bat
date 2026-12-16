@echo off
REM ============================================================
REM  Install: register autostart (current user) and launch now.
REM  After this, the proxy starts silently on every login and a
REM  watchdog keeps it alive. No window ever appears.
REM  (Delegates the real work to: python proxy.py install)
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

%PYEXE% proxy.py install
ECHO Done. You can close this window.
ENDLOCAL
pause
GOTO :EOF

:NATIVE
"%NATIVEEXE%" install %*
ECHO Done. You can close this window.
ENDLOCAL
pause
